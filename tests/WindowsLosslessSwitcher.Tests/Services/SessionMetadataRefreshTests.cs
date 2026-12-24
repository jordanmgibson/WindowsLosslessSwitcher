using System.Runtime.InteropServices;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class SessionMetadataRefreshTests
{
    [Fact]
    public async Task TransientInitialRead_PublishesTrackWithoutAnotherSessionEvent()
    {
        await using var source = CreateSource();
        var session = new object();
        var delays = new List<TimeSpan>();
        using var refresh = new SessionMetadataRefresh((delay, _) =>
        {
            delays.Add(delay);
            return Task.CompletedTask;
        });
        refresh.SetSession(session);
        var reads = 0;
        var failures = 0;
        var published = new List<string?>();
        var resumed = 0;
        source.TrackChanged += (_, track) => published.Add(track.Title);
        source.PlaybackResumed += (_, _) =>
        {
            Assert.Equal(["Recovered"], published);
            Assert.Equal("Recovered", source.GetSessionSnapshot().Title);
            resumed++;
        };

        await refresh.RefreshAsync(session, _ =>
        {
            // Models either GSMTC media-properties or playback-info read failing once.
            if (++reads == 1) throw new COMException("Session not ready");
            return Task.FromResult(CreateTrack("Recovered"));
        }, (track, token) => Publish(source, refresh, track, token), (_, _) => failures++, requestPlaybackResume: true);

        Assert.Equal(2, reads);
        Assert.Equal(1, failures);
        Assert.Equal([TimeSpan.FromMilliseconds(100)], delays);
        Assert.Equal(["Recovered"], published);
        Assert.Equal("Recovered", source.GetSessionSnapshot().Title);
        Assert.Equal(1, resumed);
    }

    [Fact]
    public async Task SuccessfulRead_PublishesSynchronouslyWithoutDelayOrRetry()
    {
        await using var source = CreateSource();
        using var refresh = new SessionMetadataRefresh((_, _) => throw new InvalidOperationException("Unexpected delay"));
        var session = new object();
        refresh.SetSession(session);
        var reads = 0;
        var task = refresh.RefreshAsync(session, _ =>
        {
            reads++;
            return Task.FromResult(CreateTrack("Immediate"));
        }, (track, token) => Publish(source, refresh, track, token), (_, _) => throw new InvalidOperationException("Unexpected failure"));

        Assert.True(task.IsCompletedSuccessfully);
        Assert.Equal(1, reads);
        Assert.Equal("Immediate", source.GetSessionSnapshot().Title);
    }

    [Fact]
    public async Task PersistentReadFailure_StopsAfterThreeRetries()
    {
        var session = new object();
        var delays = new List<TimeSpan>();
        using var refresh = new SessionMetadataRefresh((delay, _) =>
        {
            delays.Add(delay);
            return Task.CompletedTask;
        });
        refresh.SetSession(session);
        var reads = 0;
        var attempts = new List<int>();
        await refresh.RefreshAsync<TrackSnapshot>(session, _ =>
        {
            reads++;
            throw new COMException("Unavailable");
        }, (_, _) => throw new InvalidOperationException("Unexpected publish"), (_, attempt) => attempts.Add(attempt));

        Assert.Equal(4, reads);
        Assert.Equal([1, 2, 3, 4], attempts);
        Assert.Equal([100, 250, 500], delays.Select(delay => (int)delay.TotalMilliseconds));
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task MetadataSupersedingPlaying_PublishesNewestTrackAndDeliversResumeOnlyOnce(bool failFirstRead)
    {
        await using var source = CreateSource();
        var blocked = new TaskCompletionSource<TrackSnapshot>(TaskCreationOptions.RunContinuationsAsynchronously);
        var retryStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var refresh = new SessionMetadataRefresh(async (_, token) =>
        {
            retryStarted.SetResult();
            await Task.Delay(Timeout.InfiniteTimeSpan, token);
        });
        var session = new object();
        refresh.SetSession(session);
        var published = new List<string?>();
        var resumed = 0;
        source.TrackChanged += (_, track) => published.Add(track.Title);
        source.PlaybackResumed += (_, _) => resumed++;
        // Prime the same track: the winning media-properties callback will not raise
        // TrackChanged, so it must deliver the pending resume independently.
        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("New")),
            (track, token) => Publish(source, refresh, track, token), (_, _) => { });
        Assert.Equal(["New"], published);
        Assert.Equal(0, resumed);
        published.Clear();
        var oldReads = 0;
        var old = refresh.RefreshAsync(session, _ =>
        {
            oldReads++;
            return failFirstRead ? Task.FromException<TrackSnapshot>(new COMException("Not ready")) : blocked.Task;
        }, (track, token) => Publish(source, refresh, track, token), (_, _) => { }, requestPlaybackResume: true);
        if (failFirstRead) await retryStarted.Task.WaitAsync(TimeSpan.FromSeconds(5));

        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("New")),
            (track, token) => Publish(source, refresh, track, token), (_, _) => { });
        blocked.TrySetResult(CreateTrack("Old")); // The native provider may ignore cancellation.
        await old.WaitAsync(TimeSpan.FromSeconds(5));

        Assert.Equal(1, oldReads);
        Assert.Empty(published);
        Assert.Equal("New", source.GetSessionSnapshot().Title);
        Assert.Equal(1, resumed);
        // Later metadata is not another resume, even when it describes a Playing session.
        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("New")),
            (track, token) => Publish(source, refresh, track, token), (_, _) => { });
        Assert.Equal(1, resumed);
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task DetachOrDispose_RejectsLateReadAndOldSessionCallback(bool dispose)
    {
        await using var source = CreateSource();
        using var refresh = new SessionMetadataRefresh();
        var session = new object();
        refresh.SetSession(session);
        var blocked = new TaskCompletionSource<TrackSnapshot>(TaskCreationOptions.RunContinuationsAsynchronously);
        var read = refresh.RefreshAsync(session, _ => blocked.Task,
            (track, token) => Publish(source, refresh, track, token), (_, _) => { });
        if (dispose) refresh.Dispose(); else refresh.SetSession(null);
        blocked.SetResult(CreateTrack("Old"));
        await read.WaitAsync(TimeSpan.FromSeconds(5));
        var staleReadCalls = 0;
        await refresh.RefreshAsync(session, _ =>
        {
            staleReadCalls++;
            return Task.FromResult(CreateTrack("Stale callback"));
        }, (track, token) => Publish(source, refresh, track, token), (_, _) => { });

        Assert.Equal(0, staleReadCalls);
        Assert.Null(source.GetSessionSnapshot().Title);
    }

    [Fact]
    public async Task ReattachedSameSessionObject_InvalidatesPriorLifetime()
    {
        await using var source = CreateSource();
        using var refresh = new SessionMetadataRefresh();
        var session = new object();
        refresh.SetSession(session);
        var blocked = new TaskCompletionSource<TrackSnapshot>(TaskCreationOptions.RunContinuationsAsynchronously);
        var resumes = 0;
        source.PlaybackResumed += (_, _) => resumes++;
        var old = refresh.RefreshAsync(session, _ => blocked.Task,
            (track, token) => Publish(source, refresh, track, token), (_, _) => { }, requestPlaybackResume: true);
        refresh.SetSession(null);
        refresh.SetSession(session);
        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("New lifetime")),
            (track, token) => Publish(source, refresh, track, token), (_, _) => { });
        blocked.SetResult(CreateTrack("Old lifetime"));
        await old.WaitAsync(TimeSpan.FromSeconds(5));

        Assert.Equal("New lifetime", source.GetSessionSnapshot().Title);
        Assert.Equal(0, resumes);
    }

    [Fact]
    public async Task ReentrantMetadataRefresh_ClaimsResumeOnNewestTrack()
    {
        await using var source = CreateSource();
        using var refresh = new SessionMetadataRefresh();
        var session = new object();
        refresh.SetSession(session);
        var resumes = new List<string?>();
        source.PlaybackResumed += (_, _) => resumes.Add(source.GetSessionSnapshot().Title);
        source.TrackChanged += (_, track) =>
        {
            if (track.Title == "Old")
            {
                var newer = refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("New")),
                    (updated, token) => Publish(source, refresh, updated, token), (_, _) => { });
                Assert.True(newer.IsCompletedSuccessfully);
            }
        };
        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("Old")),
            (track, token) => Publish(source, refresh, track, token), (_, _) => { }, requestPlaybackResume: true);

        Assert.Equal(["New"], resumes);
    }

    [Fact]
    public async Task NonPlayingCallback_ClearsPendingResumeBeforeSupersedingMetadata()
    {
        await using var source = CreateSource();
        using var refresh = new SessionMetadataRefresh();
        var session = new object();
        refresh.SetSession(session);
        var resumes = 0;
        source.PlaybackResumed += (_, _) => resumes++;
        var blocked = new TaskCompletionSource<TrackSnapshot>(TaskCreationOptions.RunContinuationsAsynchronously);
        var playing = refresh.RefreshAsync(session, _ => blocked.Task,
            (track, token) => Publish(source, refresh, track, token), (_, _) => { }, requestPlaybackResume: true);
        refresh.ClearPlaybackResume(session);
        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("New")),
            (track, token) => Publish(source, refresh, track, token), (_, _) => { });
        blocked.SetResult(CreateTrack("Old"));
        await playing.WaitAsync(TimeSpan.FromSeconds(5));
        Assert.Equal("New", source.GetSessionSnapshot().Title);
        Assert.Equal(0, resumes);
    }

    [Fact]
    public async Task DetachedSession_DoesNotPublishLateArtworkEvenWhenTrackKeyMatches()
    {
        await using var source = CreateSource();
        using var refresh = new SessionMetadataRefresh();
        var session = new object();
        refresh.SetSession(session);
        var artwork = new TaskCompletionSource<MediaArtworkSnapshot>(TaskCreationOptions.RunContinuationsAsynchronously);
        Task? publication = null;
        await refresh.RefreshAsync(session, _ => Task.FromResult(CreateTrack("Same recording")), (track, token) =>
        {
            publication = source.ProcessResolvedSnapshotAsync(track, SessionSnapshot(track), _ => artwork.Task,
                true, "session-attached", 0, token);
        }, (_, _) => { });
        refresh.SetSession(null);
        artwork.SetResult(new MediaArtworkSnapshot([1, 2, 3], "image/jpeg", "old-revision", DateTimeOffset.UtcNow));
        await publication!.WaitAsync(TimeSpan.FromSeconds(5));

        Assert.False(source.GetArtworkSnapshot().HasArtwork);
    }

    private static void Publish(AppleMusicTrackSource source, SessionMetadataRefresh refresh, TrackSnapshot track, CancellationToken token)
    {
        var publication = source.ProcessResolvedSnapshotAsync(track, SessionSnapshot(track),
            _ => Task.FromResult(MediaArtworkSnapshot.CreateUnavailable()), true, "session-attached", 0, token,
            takePlaybackResume: refresh.TryTakePlaybackResume);
        Assert.True(publication.IsCompletedSuccessfully);
    }

    private static MediaSessionSnapshot SessionSnapshot(TrackSnapshot track) =>
        MediaSessionSnapshot.CreateUnavailable() with
        {
            Title = track.Title, SourceAppUserModelId = track.SourceAppUserModelId,
            Artist = track.Artist, Album = track.Album,
            PlaybackStatus = MediaTransportPlaybackStatus.Playing,
        };

    private static TrackSnapshot CreateTrack(string title) =>
        new("AppleMusic.exe", null, title, "Artist", "Album", "session-attached", DateTimeOffset.UtcNow);

    private static AppleMusicTrackSource CreateSource() => new(
        new DiagnosticsLogger(Path.Combine(Path.GetTempPath(), Guid.NewGuid().ToString("N"))));
}
