using System.Diagnostics;
using System.IO;
using System.Text;
using System.Text.Json.Nodes;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class DownloadPlanningTests
{
    private static readonly DateTimeOffset Now = DateTimeOffset.FromUnixTimeSeconds(1_800_000_000);
    private static readonly DownloadPlanningIdentity Identity = new("account-opaque", "library-1", "12345", "us");
    private static DownloadPlanningQuality Alac(int bits = 24, int rate = 96000) => new(DownloadPlanningCodec.Alac, bits, rate);
    private static DownloadPlanningQuality Aac(int kbps = 256) => new(DownloadPlanningCodec.Aac, AacKbps: kbps);
    private static DownloadPlanningRequest Request() => new(Identity, DownloadPlanningCeiling.HiResLossless,
        new(Identity, Now, true, DownloadPlanningSession.Authenticated, true,
            DownloadPlanningNetwork.WifiUnmetered, false, true, Aac()),
        new[] { new DownloadPlanningCandidate(Identity, Alac(), true) });

    public static IEnumerable<object[]> ResolutionMatrix()
    {
        foreach (var oldBits in new[] { 16, 24 })
        foreach (var oldRate in new[] { 44100, 48000, 88200, 96000, 176400, 192000 })
        foreach (var newBits in new[] { 16, 24 })
        foreach (var newRate in new[] { 44100, 48000, 88200, 96000, 176400, 192000 })
            yield return new object[] { oldBits, oldRate, newBits, newRate,
                newBits >= oldBits && newRate >= oldRate && (newBits > oldBits || newRate > oldRate) };
    }

    [Theory]
    [MemberData(nameof(ResolutionMatrix))]
    public void ResolutionMatrixNeverTradesPrecisionForRate(int oldBits, int oldRate, int newBits, int newRate, bool improvement)
    {
        var previous = Alac(oldBits, oldRate);
        var target = Alac(newBits, newRate);
        Assert.Equal(improvement, target.Improves(previous));
        var request = Request();
        var result = DownloadUpgradePlanner.Plan(request with
        {
            Evidence = request.Evidence with { LocalQuality = previous },
            Candidates = new[] { new DownloadPlanningCandidate(Identity, target, true) },
        }, Now);
        Assert.Equal(improvement ? DownloadPlanningDecision.ReadyForIntent : DownloadPlanningDecision.NoImprovement, result.Decision);
        Assert.Equal(improvement, result.CanEnqueue);
    }

    [Theory]
    [InlineData(DownloadPlanningNetwork.Unknown, false, false, DownloadPlanningDecision.NetworkUnknown)]
    [InlineData(DownloadPlanningNetwork.Offline, true, false, DownloadPlanningDecision.WifiRequired)]
    [InlineData(DownloadPlanningNetwork.Other, true, false, DownloadPlanningDecision.WifiRequired)]
    [InlineData(DownloadPlanningNetwork.WifiMetered, false, false, DownloadPlanningDecision.UnmeteredWifiRequired)]
    [InlineData(DownloadPlanningNetwork.WifiMetered, true, true, DownloadPlanningDecision.UnmeteredWifiRequired)]
    [InlineData(DownloadPlanningNetwork.WifiMetered, true, false, DownloadPlanningDecision.ReadyForIntent)]
    [InlineData(DownloadPlanningNetwork.WifiUnmetered, false, true, DownloadPlanningDecision.ReadyForIntent)]
    public void NetworkPolicyRequiresExplicitWifi(DownloadPlanningNetwork network, bool allowMetered, bool requireUnmetered, DownloadPlanningDecision decision)
    {
        var request = Request();
        var result = DownloadUpgradePlanner.Plan(request with
        {
            Evidence = request.Evidence with { Network = network },
            AllowMeteredWifi = allowMetered, RequireUnmeteredWifi = requireUnmetered,
        }, Now);
        Assert.Equal(decision, result.Decision);
    }

    [Theory]
    [InlineData("identity", DownloadPlanningDecision.IdentityUnverified)]
    [InlineData("account", DownloadPlanningDecision.IdentityChanged)]
    [InlineData("song", DownloadPlanningDecision.IdentityChanged)]
    [InlineData("storefront", DownloadPlanningDecision.IdentityChanged)]
    [InlineData("expired", DownloadPlanningDecision.StaleEvidence)]
    [InlineData("future", DownloadPlanningDecision.StaleEvidence)]
    [InlineData("session", DownloadPlanningDecision.SessionUnknown)]
    [InlineData("signin", DownloadPlanningDecision.ReauthenticationRequired)]
    [InlineData("cloud", DownloadPlanningDecision.CloudAccessUnverified)]
    [InlineData("playing", DownloadPlanningDecision.CurrentlyPlaying)]
    [InlineData("playback", DownloadPlanningDecision.PlaybackUnknown)]
    [InlineData("local", DownloadPlanningDecision.LocalStateUnknown)]
    [InlineData("quality", DownloadPlanningDecision.LocalQualityUnknown)]
    public void MissingOrChangedEvidenceNeverPlans(string change, DownloadPlanningDecision decision)
    {
        var request = Request();
        var evidence = request.Evidence;
        evidence = change switch
        {
            "identity" => evidence with { IdentityVerified = false },
            "account" => evidence with { Identity = Identity with { AccountScope = "other" } },
            "song" => evidence with { Identity = Identity with { CatalogId = "67890" } },
            "storefront" => evidence with { Identity = Identity with { Storefront = "ca" } },
            "expired" => evidence with { ObservedAt = Now.AddSeconds(-30).AddTicks(-1) },
            "future" => evidence with { ObservedAt = Now.AddTicks(1) },
            "session" => evidence with { Session = DownloadPlanningSession.Unknown },
            "signin" => evidence with { Session = DownloadPlanningSession.ReauthenticationRequired },
            "cloud" => evidence with { AccountBoundCloudAccessVerified = false },
            "playing" => evidence with { CurrentlyPlaying = true },
            "playback" => evidence with { CurrentlyPlaying = null },
            "local" => evidence with { Downloaded = null },
            _ => evidence with { LocalQuality = null },
        };
        var result = DownloadUpgradePlanner.Plan(request with { Evidence = evidence }, Now);
        Assert.Equal(decision, result.Decision);
        Assert.Null(result.TargetQuality);
        Assert.False(result.CanEnqueue);
    }

    [Fact]
    public void CeilingsDoNotInventResolutionOrSelectUnverifiedAndWrongBindings()
    {
        var request = Request();
        Assert.Equal(DownloadPlanningDecision.NoVerifiedVariant,
            DownloadUpgradePlanner.Plan(request with { Ceiling = DownloadPlanningCeiling.Lossless }, Now).Decision);
        Assert.Equal(DownloadPlanningDecision.NoVerifiedVariant,
            DownloadUpgradePlanner.Plan(request with { Candidates = Array.Empty<DownloadPlanningCandidate>() }, Now).Decision);
        foreach (var candidate in new[]
        {
            new DownloadPlanningCandidate(Identity, Alac(), false),
            new DownloadPlanningCandidate(Identity with { AccountScope = "other" }, Alac(), true),
            new DownloadPlanningCandidate(Identity with { CatalogId = "67890" }, Alac(), true),
            new DownloadPlanningCandidate(Identity with { Storefront = "ca" }, Alac(), true),
        })
            Assert.Equal(DownloadPlanningDecision.NoVerifiedVariant,
                DownloadUpgradePlanner.Plan(request with { Candidates = new[] { candidate } }, Now).Decision);
    }

    [Fact]
    public void IncomparableMaximaRequireChoiceAndDuplicateVariantsDoNot()
    {
        var request = Request();
        var variants = new[] { new DownloadPlanningCandidate(Identity, Alac(16, 192000), true),
            new DownloadPlanningCandidate(Identity, Alac(24, 96000), true) };
        Assert.Equal(DownloadPlanningDecision.ChoiceRequired, DownloadUpgradePlanner.Plan(request with { Candidates = variants }, Now).Decision);
        Assert.Equal(Alac(), DownloadUpgradePlanner.Plan(request with { Candidates = new[] { variants[1], variants[1] } }, Now).TargetQuality);
    }

    [Theory]
    [InlineData(DownloadPlanningCodec.Alac, 20, 44100, 0)]
    [InlineData(DownloadPlanningCodec.Alac, 24, 45000, 0)]
    [InlineData(DownloadPlanningCodec.Alac, 32, 96000, 0)]
    [InlineData(DownloadPlanningCodec.Alac, 24, 96000, 256)]
    [InlineData(DownloadPlanningCodec.Aac, 16, 0, 256)]
    [InlineData(DownloadPlanningCodec.Aac, 0, 44100, 256)]
    [InlineData(DownloadPlanningCodec.Aac, 0, 0, 0)]
    [InlineData(DownloadPlanningCodec.Aac, 0, 0, 257)]
    [InlineData((DownloadPlanningCodec)999, 0, 0, 256)]
    public void InvalidQualityCannotBecomeACandidate(DownloadPlanningCodec codec, int bits, int rate, int kbps)
    {
        var quality = new DownloadPlanningQuality(codec, bits, rate, kbps);
        Assert.False(quality.IsValid);
        Assert.False(quality.Improves(Aac()));
        var request = Request() with { Candidates = new[] { new DownloadPlanningCandidate(Identity, quality, true) } };
        Assert.False(DownloadUpgradePlanner.Plan(request, Now).CanEnqueue);
    }

    [Fact]
    public void FreshnessBoundaryAndNewDownloadAreExplicit()
    {
        var request = Request();
        request = request with { Evidence = request.Evidence with { ObservedAt = Now.AddSeconds(-30), Downloaded = false, LocalQuality = null } };
        Assert.True(DownloadUpgradePlanner.Plan(request, Now).CanEnqueue);
        Assert.True(Alac().Improves(Aac()));
        Assert.False(Aac().Improves(Alac()));
        Assert.True(Aac(256).Improves(Aac(128)));
        Assert.False(Aac(128).Improves(Aac(256)));
    }

    [Fact]
    public void DurableIntentsDeduplicateAndLocalCommandsRemainMetadataOnly()
    {
        using var fixture = new StoreFixture();
        var job = fixture.Store.Enqueue(Identity, Alac(), Aac(), true, Now);
        var revision = fixture.Store.Read().Revision;
        Assert.Equal(job, fixture.Store.Enqueue(Identity, Alac(), Aac(), true, Now));
        Assert.Equal(revision, fixture.Store.Read().Revision);
        Assert.Throws<InvalidOperationException>(() => fixture.Store.Enqueue(Identity, Alac(), Aac(), false, Now));
        Assert.Throws<InvalidOperationException>(() => fixture.Store.Enqueue(Identity, Alac(24, 192000), Aac(), true, Now));
        Assert.Equal(DownloadPlanningIntentState.Paused, fixture.Store.Pause(job.Id, Now).State);
        Assert.Equal(DownloadPlanningIntentState.Pending, new DownloadIntentStore(fixture.Path).Resume(job.Id, Now).State);
        Assert.Equal(DownloadPlanningIntentState.Cancelled, fixture.Store.Cancel(job.Id, Now).State);
        Assert.Equal(DownloadPlanningIntentState.Pending, fixture.Store.Retry(job.Id, Now).State);
        Assert.True(fixture.Store.Read().Jobs.Single().RequireUnmeteredWifi);
        Assert.Null(job.AttemptId);
    }

    [Fact]
    public void AccountScopesStaySeparateAndClockRollbackPreservesJournal()
    {
        using var fixture = new StoreFixture();
        var first = fixture.Store.Enqueue(Identity, Alac(), now: Now);
        fixture.Store.Enqueue(Identity with { AccountScope = "other" }, Alac(), now: Now);
        Assert.Equal(2, fixture.Store.Read().Jobs.Count);
        var original = File.ReadAllBytes(fixture.Path);
        Assert.Throws<InvalidOperationException>(() => fixture.Store.Pause(first.Id, Now.AddTicks(-1)));
        Assert.Equal(original, File.ReadAllBytes(fixture.Path));
    }

    [Fact]
    public void RunningAttemptReopensAsDurableUncertaintyAndCannotBeReplayed()
    {
        using var fixture = new StoreFixture();
        var job = fixture.Store.Enqueue(Identity, Alac(), now: Now);
        var json = JsonNode.Parse(File.ReadAllText(fixture.Path))!;
        var attempt = Guid.NewGuid();
        json["jobs"]![0]!["state"] = "InFlight";
        json["jobs"]![0]!["attemptId"] = attempt.ToString();
        File.WriteAllText(fixture.Path, json.ToJsonString());
        var reopened = new DownloadIntentStore(fixture.Path);
        Assert.Equal(DownloadPlanningIntentState.Uncertain, reopened.Read().Jobs.Single().State);
        Assert.Equal(attempt, reopened.Read().Jobs.Single().AttemptId);
        var original = File.ReadAllBytes(fixture.Path);
        Assert.Throws<InvalidOperationException>(() => reopened.Retry(job.Id, Now));
        Assert.Throws<InvalidOperationException>(() => reopened.Resume(job.Id, Now));
        Assert.Throws<InvalidOperationException>(() => reopened.Pause(job.Id, Now));
        Assert.Throws<InvalidOperationException>(() => reopened.Cancel(job.Id, Now));
        Assert.Equal(original, File.ReadAllBytes(fixture.Path));
        Assert.Equal(DownloadPlanningIntentState.Uncertain, reopened.Enqueue(Identity, Alac(), now: Now).State);
    }

    [Theory]
    [InlineData("unknown")]
    [InlineData("version")]
    [InlineData("duplicate")]
    [InlineData("invalidQuality")]
    [InlineData("truncated")]
    [InlineData("nullJobs")]
    [InlineData("missingAttempt")]
    public void CorruptJournalsAreRejectedWithoutReplacementOrPrivateErrorText(string change)
    {
        using var fixture = new StoreFixture();
        fixture.Store.Enqueue(Identity, Alac(), now: Now);
        var json = JsonNode.Parse(File.ReadAllText(fixture.Path))!;
        switch (change)
        {
            case "unknown": json["private-secret-value"] = "account-value"; break;
            case "version": json["version"] = 999; break;
            case "invalidQuality": json["jobs"]![0]!["targetQuality"]!["bitDepth"] = 32; break;
            case "nullJobs": json["jobs"] = null; break;
            case "missingAttempt": json["jobs"]![0]!["state"] = "InFlight"; break;
        }
        var text = json.ToJsonString();
        if (change == "duplicate") text = text.Insert(1, "\"version\":1,");
        if (change == "truncated") text = text[..^5];
        File.WriteAllText(fixture.Path, text);
        var error = Assert.Throws<InvalidDataException>(() => fixture.Store.Read());
        Assert.DoesNotContain("private-secret", error.Message);
        Assert.DoesNotContain(Identity.AccountScope, error.Message);
        Assert.Equal(text, File.ReadAllText(fixture.Path));
    }

    [Fact]
    public void StableWriterLockAndAbandonedTemporaryPreserveCommittedIntent()
    {
        using var fixture = new StoreFixture();
        var job = fixture.Store.Enqueue(Identity, Alac(), now: Now);
        var original = File.ReadAllBytes(fixture.Path);
        File.WriteAllText(fixture.Path + ".interrupted.pending", "partial unpublished data");
        using (var writer = new FileStream(fixture.Path + ".lock", FileMode.Open, FileAccess.ReadWrite, FileShare.None))
            Assert.ThrowsAny<IOException>(() => new DownloadIntentStore(fixture.Path).Cancel(job.Id, Now));
        Assert.Equal(original, File.ReadAllBytes(fixture.Path));
        Assert.Equal(job, new DownloadIntentStore(fixture.Path).Read().Jobs.Single());
        Assert.Equal(DownloadPlanningIntentState.Cancelled, fixture.Store.Cancel(job.Id, Now).State);
    }

    [Fact]
    public void CrashedSeparateWriterReleasesLockWithoutPublishingItsPartialJournal()
    {
        if (!OperatingSystem.IsWindows()) return;
        using var fixture = new StoreFixture();
        var job = fixture.Store.Enqueue(Identity, Alac(), now: Now);
        var original = File.ReadAllBytes(fixture.Path);
        const string script = "$p = $env:WLS_INTENT_TEST_PATH; " +
            "$f = [System.IO.File]::Open($p + '.lock', [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None); " +
            "[System.IO.File]::WriteAllText($p + '.child.pending', '{unpublished'); " +
            "[System.IO.File]::WriteAllText($p + '.ready', 'ready'); Start-Sleep -Seconds 60";
        var info = new ProcessStartInfo
        {
            FileName = System.IO.Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System), "WindowsPowerShell", "v1.0", "powershell.exe"),
            UseShellExecute = false, CreateNoWindow = true,
        };
        info.ArgumentList.Add("-NoProfile");
        info.ArgumentList.Add("-NonInteractive");
        info.ArgumentList.Add("-EncodedCommand");
        info.ArgumentList.Add(Convert.ToBase64String(Encoding.Unicode.GetBytes(script)));
        info.Environment["WLS_INTENT_TEST_PATH"] = fixture.Path;
        using var child = Process.Start(info)!;
        try
        {
            var timer = Stopwatch.StartNew();
            while (!File.Exists(fixture.Path + ".ready") && !child.HasExited && timer.Elapsed < TimeSpan.FromSeconds(10))
                Thread.Sleep(20);
            Assert.True(File.Exists(fixture.Path + ".ready"), "The separate journal-writer fixture did not become ready.");
            Assert.ThrowsAny<IOException>(() => fixture.Store.Cancel(job.Id, Now));
            Assert.Equal(original, File.ReadAllBytes(fixture.Path));
            child.Kill(entireProcessTree: true);
            Assert.True(child.WaitForExit(5000));
            Assert.Equal(job, new DownloadIntentStore(fixture.Path).Read().Jobs.Single());
            Assert.Equal(DownloadPlanningIntentState.Cancelled, fixture.Store.Cancel(job.Id, Now).State);
        }
        finally
        {
            if (!child.HasExited) { child.Kill(entireProcessTree: true); child.WaitForExit(5000); }
        }
    }

    [Fact]
    public void OversizedJournalAndBoundedCapacityDoNotEvictExistingJobs()
    {
        using var fixture = new StoreFixture();
        fixture.Store.Enqueue(Identity, Alac(), now: Now);
        var json = JsonNode.Parse(File.ReadAllText(fixture.Path))!;
        var first = json["jobs"]![0]!.DeepClone();
        var jobs = new JsonArray();
        for (var index = 0; index < DownloadIntentStore.MaximumJobs; index++)
        {
            var next = first.DeepClone();
            next["id"] = Guid.NewGuid().ToString();
            next["identity"]!["libraryId"] = "library-" + index;
            jobs.Add(next);
        }
        json["jobs"] = jobs;
        File.WriteAllText(fixture.Path, json.ToJsonString());
        var original = File.ReadAllBytes(fixture.Path);
        Assert.Throws<InvalidOperationException>(() => fixture.Store.Enqueue(Identity with { LibraryId = "new" }, Alac(), now: Now));
        Assert.Equal(original, File.ReadAllBytes(fixture.Path));
        File.WriteAllBytes(fixture.Path, new byte[DownloadIntentStore.MaximumJournalBytes + 1]);
        Assert.Throws<InvalidDataException>(() => fixture.Store.Read());
        Assert.Equal(DownloadIntentStore.MaximumJournalBytes + 1, new FileInfo(fixture.Path).Length);
    }

    private sealed class StoreFixture : IDisposable
    {
        private readonly string _directory = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "wls-planning-" + Guid.NewGuid().ToString("N"));
        public string Path { get; }
        public DownloadIntentStore Store { get; }
        public StoreFixture()
        {
            Directory.CreateDirectory(_directory);
            Path = System.IO.Path.Combine(_directory, "intents.json");
            Store = new(Path);
        }
        public void Dispose() => Directory.Delete(_directory, recursive: true);
    }
}
