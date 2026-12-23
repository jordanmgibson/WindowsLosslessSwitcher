using System.Net.Http;
using System.Text.Json;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class AppleMusicCatalogResolverTests
{
    // ── TryGetHighestLosslessVariant ──────────────────────────────────────────

    [Fact]
    public void TryGetHighestLosslessVariant_ReturnsFalseForEmptyManifest()
    {
        var result = AppleMusicCatalogResolver.TryGetHighestLosslessVariant(string.Empty, out _, out _);

        Assert.False(result);
    }

    [Fact]
    public void TryGetHighestLosslessVariant_ReturnsFalseWhenNoLosslessLines()
    {
        const string manifest = """
            #EXTM3U
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",DEFAULT=YES
            #EXT-X-STREAM-INF:BANDWIDTH=256000,CODECS="mp4a.40.2"
            audio.m3u8
            """;

        var result = AppleMusicCatalogResolver.TryGetHighestLosslessVariant(manifest, out _, out _);

        Assert.False(result);
    }

    [Fact]
    public void TryGetHighestLosslessVariant_ParsesSingleLosslessVariant()
    {
        const string manifest = """
            #EXTM3U
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="alac_96000_24",NAME="English",DEFAULT=YES,SAMPLE-RATE=96000,BIT-DEPTH=24
            """;

        var result = AppleMusicCatalogResolver.TryGetHighestLosslessVariant(manifest, out var sampleRate, out var bitDepth);

        Assert.True(result);
        Assert.Equal(96000, sampleRate);
        Assert.Equal(24, bitDepth);
    }

    [Fact]
    public void TryGetHighestLosslessVariant_ReturnsHighestSampleRateWhenMultipleVariants()
    {
        const string manifest = """
            #EXTM3U
            #EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=44100,BIT-DEPTH=16
            #EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=192000,BIT-DEPTH=24
            #EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=96000,BIT-DEPTH=24
            """;

        var result = AppleMusicCatalogResolver.TryGetHighestLosslessVariant(manifest, out var sampleRate, out var bitDepth);

        Assert.True(result);
        Assert.Equal(192000, sampleRate);
        Assert.Equal(24, bitDepth);
    }

    [Fact]
    public void TryGetHighestLosslessVariant_PrefersHigherBitDepthAtSameSampleRate()
    {
        const string manifest = """
            #EXTM3U
            #EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=96000,BIT-DEPTH=16
            #EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=96000,BIT-DEPTH=24
            """;

        var result = AppleMusicCatalogResolver.TryGetHighestLosslessVariant(manifest, out var sampleRate, out var bitDepth);

        Assert.True(result);
        Assert.Equal(96000, sampleRate);
        Assert.Equal(24, bitDepth);
    }

    // ── GetDeveloperTokenAsync ────────────────────────────────────────────────

    [Fact]
    public async Task GetDeveloperTokenAsync_ReturnsNullWhenBrowsePageFails()
    {
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(null));

        var token = await resolver.GetDeveloperTokenAsync(CancellationToken.None);

        Assert.Null(token);
    }

    [Fact]
    public async Task GetDeveloperTokenAsync_ReturnsNullWhenScriptUrlNotFound()
    {
        // Browse page has no matching script src.
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>("<html>no script</html>"));

        var token = await resolver.GetDeveloperTokenAsync(CancellationToken.None);

        Assert.Null(token);
    }

    [Fact]
    public async Task GetDeveloperTokenAsync_ReturnsNullWhenScriptHasNoToken()
    {
        // Browse page has a script link; the script itself has no JWT.
        var resolver = CreateResolver(sendAsync: (request, _) =>
        {
            var html = request.RequestUri!.AbsolutePath.EndsWith("browse", StringComparison.Ordinal)
                ? "<html><script src=\"/assets/index-abc123.js\"></script></html>"
                : "var x = 'no token here';";
            return Task.FromResult<string?>(html);
        });

        var token = await resolver.GetDeveloperTokenAsync(CancellationToken.None);

        Assert.Null(token);
    }

    [Fact]
    public async Task GetDeveloperTokenAsync_ParsesTokenFromScript()
    {
        // Build a minimal JWT (header.payload.signature) with a future expiry.
        var expiry = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds();
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = expiry }));
        var fakeJwt = $"eyJhbGciOiJFUzI1NiJ9.{payload}.fakesignature";

        var resolver = CreateResolver(sendAsync: (request, _) =>
        {
            var content = request.RequestUri!.AbsolutePath.EndsWith("browse", StringComparison.Ordinal)
                ? "<html><script src=\"/assets/index-abc123.js\"></script></html>"
                : $"var token = '{fakeJwt}';";
            return Task.FromResult<string?>(content);
        });

        var token = await resolver.GetDeveloperTokenAsync(CancellationToken.None);

        Assert.Equal(fakeJwt, token);
    }

    [Fact]
    public async Task GetDeveloperTokenAsync_CachesTokenAndDoesNotRefetchUntilExpiry()
    {
        var fetchCount = 0;
        var expiry = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds();
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = expiry }));
        var fakeJwt = $"eyJhbGciOiJFUzI1NiJ9.{payload}.sig";

        var resolver = CreateResolver(sendAsync: (request, _) =>
        {
            fetchCount++;
            var content = request.RequestUri!.AbsolutePath.EndsWith("browse", StringComparison.Ordinal)
                ? "<html><script src=\"/assets/index-abc123.js\"></script></html>"
                : $"var t = '{fakeJwt}';";
            return Task.FromResult<string?>(content);
        });

        var first = await resolver.GetDeveloperTokenAsync(CancellationToken.None);
        var second = await resolver.GetDeveloperTokenAsync(CancellationToken.None);

        // Two HTTP round-trips per fetch (browse page + script), so fetchCount == 2 means cached.
        Assert.Equal(first, second);
        Assert.Equal(2, fetchCount);
    }

    // ── SearchBestMatchAsync ──────────────────────────────────────────────────

    [Fact]
    public async Task SearchBestMatchAsync_ReturnsNullWhenApiReturnsEmpty()
    {
        var emptyResponse = JsonSerializer.Serialize(new
        {
            results = new { songs = new { data = Array.Empty<object>() } },
        });
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(emptyResponse));
        var track = CreateTrack("Song", "Artist");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.Null(match);
    }

    [Fact]
    public async Task SearchBestMatchAsync_ReturnsNullForLowScoreMatch()
    {
        // A result that shares nothing meaningful with the query.
        var response = BuildSearchResponse("Completely Different Title", "Completely Different Artist", "Different Album");
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack("Midnight Rain", "Taylor Swift");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.Null(match);
    }

    [Fact]
    public async Task SearchBestMatchAsync_ReturnsMatchForExactTitleAndArtist()
    {
        var response = BuildSearchResponse("Midnight Rain", "Taylor Swift", "Midnights");
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack("Midnight Rain", "Taylor Swift");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.NotNull(match);
        Assert.Equal("Midnight Rain", match!.Value.Title);
    }

    [Fact]
    public async Task SearchBestMatchAsync_RejectsExactTitleWithOnlyArtistOverlap()
    {
        // Exact title (100) + artist overlap only (25) + no album match (0) = 125, which is below the
        // raised MinimumAcceptedScore of 150. This guards a local file with similar-but-not-exact
        // artist metadata from being treated as the catalog track.
        var response = BuildSearchResponse("Shared Title", "Future & Metro Boomin", "Some Other Album");
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack("Shared Title", "Drake & Future");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.Null(match);
    }

    [Fact]
    public async Task ResolveAsync_NoCatalogMatch_CachesNegativeAndSkipsSearchOnReplay()
    {
        var expiry = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds();
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = expiry }));
        var fakeJwt = $"eyJhbGciOiJFUzI1NiJ9.{payload}.sig";
        var requests = 0;

        Task<string?> SendAsync(HttpRequestMessage request, CancellationToken _)
        {
            Interlocked.Increment(ref requests);
            var uri = request.RequestUri!;
            if (uri.AbsolutePath.EndsWith("browse", StringComparison.Ordinal))
            {
                return Task.FromResult<string?>("<html><script src=\"/assets/index-abc123.js\"></script></html>");
            }

            if (uri.AbsolutePath.Contains("/search", StringComparison.Ordinal))
            {
                // A live catalog response that simply has nothing acceptable for this track.
                return Task.FromResult<string?>(BuildSearchResponse("Unrelated Song", "Unrelated Artist", "Unrelated Album"));
            }

            return Task.FromResult<string?>($"var t = '{fakeJwt}';");
        }

        var directory = Path.Combine(
            Path.GetTempPath(),
            "WindowsLosslessSwitcher.Tests",
            Guid.NewGuid().ToString("N"));

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var resolver = new AppleMusicCatalogResolver(logger, store, SendAsync, "us");
            var track = CreateTrack("Local Leak", "Some Artist");

            // First play: full lookup, no match, negative cached.
            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));
            Assert.True(store.TryGet(FormatCacheKey.Create("us", track), out var entry));
            Assert.NotNull(entry);
            Assert.True(entry.NoMatch);

            // Replay: not a single network request.
            var requestsAfterFirst = requests;
            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));
            Assert.Equal(requestsAfterFirst, requests);
        }
        finally
        {
            if (Directory.Exists(directory))
            {
                Directory.Delete(directory, recursive: true);
            }
        }
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task ResolveAsync_ExpiredOrFutureNoMatch_SearchesAgain(bool futureDated)
    {
        var expiry = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds();
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = expiry }));
        var fakeJwt = $"eyJhbGciOiJFUzI1NiJ9.{payload}.sig";
        var searches = 0;
        var requests = 0;

        Task<string?> SendAsync(HttpRequestMessage request, CancellationToken _)
        {
            Interlocked.Increment(ref requests);
            var uri = request.RequestUri!;
            if (uri.AbsolutePath.EndsWith("browse", StringComparison.Ordinal))
            {
                return Task.FromResult<string?>("<html><script src=\"/assets/index-abc123.js\"></script></html>");
            }

            if (uri.AbsolutePath.Contains("/search", StringComparison.Ordinal))
            {
                Interlocked.Increment(ref searches);
                return Task.FromResult<string?>(BuildSearchResponse("Unrelated Song", "Unrelated Artist", "Unrelated Album"));
            }

            return Task.FromResult<string?>($"var t = '{fakeJwt}';");
        }

        var directory = Path.Combine(
            Path.GetTempPath(),
            "WindowsLosslessSwitcher.Tests",
            Guid.NewGuid().ToString("N"));

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var resolver = new AppleMusicCatalogResolver(logger, store, SendAsync, "us");
            var track = CreateTrack("Local Leak", "Some Artist");
            // A clock correction can leave an entry dated years into the future.
            // Neither that entry nor one past its retry window may suppress searches.
            var storedAtUtc = futureDated
                ? DateTimeOffset.UtcNow.AddYears(10)
                : DateTimeOffset.UtcNow - AppleMusicCatalogResolver.NoMatchRetryInterval - TimeSpan.FromDays(1);
            Assert.True(store.StoreNoMatch(
                FormatCacheKey.Create("us", track),
                storedAtUtc));

            var beforeLookup = DateTimeOffset.UtcNow;
            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));

            // The stale entry no longer suppresses the lookup (a lookup runs up to three
            // search attempts).
            Assert.InRange(searches, 1, 3);
            // The entry is refreshed, so the next replay skips again.
            Assert.True(store.TryGet(FormatCacheKey.Create("us", track), out var entry));
            Assert.NotNull(entry);
            Assert.True(entry.NoMatch);
            Assert.InRange(entry.LastVerifiedAtUtc, beforeLookup, DateTimeOffset.UtcNow);
            var requestsAfterLookup = requests;
            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));
            Assert.Equal(requestsAfterLookup, requests);
        }
        finally
        {
            if (Directory.Exists(directory))
            {
                Directory.Delete(directory, recursive: true);
            }
        }
    }

    [Fact]
    public async Task ResolveAsync_StoresCatalogMatchInCache()
    {
        const string manifest =
            """
            #EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=44100,BIT-DEPTH=16
            """;
        var expiry = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds();
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = expiry }));
        var fakeJwt = $"eyJhbGciOiJFUzI1NiJ9.{payload}.sig";
        var songDetailResponse = JsonSerializer.Serialize(new
        {
            data = new[]
            {
                new
                {
                    id = "12345",
                    attributes = new
                    {
                        audioTraits = new[] { "lossless" },
                        extendedAssetUrls = new { enhancedHls = "https://example.com/manifest.m3u8" },
                    },
                },
            },
        });

        Task<string?> SendAsync(HttpRequestMessage request, CancellationToken _)
        {
            var uri = request.RequestUri!;
            if (uri.AbsolutePath.EndsWith("browse", StringComparison.Ordinal))
            {
                return Task.FromResult<string?>("<html><script src=\"/assets/index-abc123.js\"></script></html>");
            }

            if (uri.Host == "example.com")
            {
                return Task.FromResult<string?>(manifest);
            }

            if (uri.AbsolutePath.Contains("/search", StringComparison.Ordinal))
            {
                return Task.FromResult<string?>(BuildSearchResponse("Track", "Artist", "Album"));
            }

            if (uri.AbsolutePath.Contains("/songs/", StringComparison.Ordinal))
            {
                return Task.FromResult<string?>(songDetailResponse);
            }

            return Task.FromResult<string?>($"var t = '{fakeJwt}';");
        }

        var directory = Path.Combine(
            Path.GetTempPath(),
            "WindowsLosslessSwitcher.Tests",
            Guid.NewGuid().ToString("N"));

        try
        {
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var resolver = new AppleMusicCatalogResolver(logger, store, SendAsync, "us");
            var track = CreateTrack("Track", "Artist");

            var result = await resolver.ResolveAsync(track, CancellationToken.None);

            Assert.NotNull(result);
            Assert.True(store.TryGet(FormatCacheKey.Create("us", track), out var entry));
            Assert.NotNull(entry);
            Assert.Equal("12345", entry.CatalogSongId);
            Assert.Equal(44100, entry.SampleRateHz);
            Assert.Equal(16, entry.BitDepth);
        }
        finally
        {
            if (Directory.Exists(directory))
            {
                Directory.Delete(directory, recursive: true);
            }
        }
    }

    [Fact]
    public async Task SearchBestMatchAsync_MatchesClassicalViaPerformerInAlbumField()
    {
        // Classical: GSMTC artist is the COMPOSER and the album field is "<performers> — <album>",
        // while Apple lists the performers as the artist. Title 100 + performer artist 50 + album 10.
        const string title = "Symphony No. 5 in C Minor, Op. 67: I. Allegro con brio";
        var response = BuildSearchResponse(title, "Vienna Philharmonic & Carlos Kleiber", "Beethoven: Symphony No. 5");
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack(title, "Ludwig van Beethoven", "Vienna Philharmonic & Carlos Kleiber — Beethoven: Symphony No. 5");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.NotNull(match);
        Assert.Equal(title, match!.Value.Title);
    }

    [Fact]
    public async Task SearchBestMatchAsync_RejectsClassicalWhenPerformerDiffers()
    {
        // A different recording of the same work (different performers/album) must NOT match — the
        // composer matches neither field and the performers differ, so the artist score is rejected.
        const string title = "Symphony No. 5 in C Minor, Op. 67: I. Allegro con brio";
        var response = BuildSearchResponse(title, "Berlin Philharmonic & Herbert von Karajan", "Beethoven: The Symphonies");
        var resolver = CreateResolver(sendAsync: (_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack(title, "Ludwig van Beethoven", "Vienna Philharmonic & Carlos Kleiber — Beethoven: Symphony No. 5");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.Null(match);
    }

    // ── ResolveStorefront ─────────────────────────────────────────────────────

    [Theory]
    [InlineData("GB", "gb")]
    [InlineData("  us  ", "us")]
    [InlineData("De", "de")]
    public void ResolveStorefront_PrefersConfiguredOverrideTrimmedAndLowercased(string configured, string expected)
    {
        var storefront = AppleMusicCatalogResolver.ResolveStorefront(
            configured,
            () => "jp",
            CreateLogger());

        Assert.Equal(expected, storefront);
    }

    [Theory]
    [InlineData(null)]
    [InlineData("")]
    [InlineData("   ")]
    public void ResolveStorefront_UsesOsRegionWhenNoOverride(string? configured)
    {
        var storefront = AppleMusicCatalogResolver.ResolveStorefront(
            configured,
            () => "JP",
            CreateLogger());

        Assert.Equal("jp", storefront);
    }

    [Theory]
    // The storefront lands in request URLs, so anything that is not two ASCII letters must be
    // rejected: M.49 numeric region codes, path fragments from a hand-edited settings file.
    [InlineData("419")]
    [InlineData("United Kingdom")]
    [InlineData("us/songs/1?x=")]
    public void ResolveStorefront_RejectsMalformedOverrideAndFallsBackToRegion(string configured)
    {
        var storefront = AppleMusicCatalogResolver.ResolveStorefront(
            configured,
            () => "gb",
            CreateLogger());

        Assert.Equal("gb", storefront);
    }

    [Theory]
    [InlineData("419")] // UN M.49 numeric code from a regional format like es-419
    [InlineData("")]
    [InlineData(null)]
    public void ResolveStorefront_DefaultsToUsWhenRegionIsUnusable(string? regionCode)
    {
        var storefront = AppleMusicCatalogResolver.ResolveStorefront(
            configuredStorefront: null,
            () => regionCode,
            CreateLogger());

        Assert.Equal("us", storefront);
    }

    [Fact]
    public void ResolveStorefront_DefaultsToUsWhenRegionDetectionThrows()
    {
        var storefront = AppleMusicCatalogResolver.ResolveStorefront(
            configuredStorefront: null,
            () => throw new InvalidOperationException("no region"),
            CreateLogger());

        Assert.Equal("us", storefront);
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    [Theory]
    [InlineData("Sān-Z, HOYO-MiX, BPM15Q & 苺りなはむ", "Sān-Z, HOYO-MiX, BPM15Q & ICHIGORINAHAMU")]
    [InlineData("Sān-Z, HOYO-MiX, BPM15Q & ICHIGORINAHAMU", "苺りなはむ, BPM15Q, HOYO-MiX & Sān-Z")]
    [InlineData("苺りなはむ", "ICHIGORINAHAMU")]
    public async Task SearchBestMatchAsync_Issue4_VerifiedArtistAliasMatchesCompleteCredits(string native, string catalog)
    {
        var response = BuildSearchResponse("心、妄想色に", catalog, "妄想色心跳 - Single");
        var resolver = CreateResolver((_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack("心、妄想色に", native, "心、妄想色に - Single");

        var match = await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None);

        Assert.NotNull(match);
        Assert.True(match.Value.Score >= 150);
    }

    [Theory]
    [InlineData("Sān-Z, HOYO-MiX, BPM15Q & Another Singer", "心、妄想色に")]
    [InlineData("Sān-Z, HOYO-MiX, BPM15Q & ICHIGORINAHAMU Cover Band", "心、妄想色に")]
    [InlineData("Sān-Z, HOYO-MiX, BPM15Q & ICHIGORINAHAMU", "Different Song")]
    public async Task SearchBestMatchAsync_Issue4_AliasDoesNotRelaxUnrelatedCreditsOrTitles(string artist, string title)
    {
        var response = BuildSearchResponse(title, artist, "妄想色心跳 - Single");
        var resolver = CreateResolver((_, _) => Task.FromResult<string?>(response));
        var track = CreateTrack("心、妄想色に", "Sān-Z, HOYO-MiX, BPM15Q & 苺りなはむ", "心、妄想色に - Single");

        Assert.Null(await resolver.SearchBestMatchAsync(track, "fake-token", CancellationToken.None));
    }

    [Theory]
    [InlineData("我没有远方", "罗琦", "随心所欲", "罗琦", "随心所欲", "cn", 44100)]
    [InlineData("心、妄想色に", "Sān-Z, HOYO-MiX, BPM15Q & 苺りなはむ", "心、妄想色に - Single", "Sān-Z, HOYO-MiX, BPM15Q & ICHIGORINAHAMU", "妄想色心跳 - Single", "tw", 48000)]
    public async Task ResolveAsync_Issue4_ReportedRecordingUsesItsCatalogManifest(
        string title, string nativeArtist, string nativeAlbum, string catalogArtist, string catalogAlbum, string storefront, int rate)
    {
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds() }));
        var search = BuildSearchResponse(title, catalogArtist, catalogAlbum);
        var resolver = new AppleMusicCatalogResolver(CreateLogger(), (request, _) =>
        {
            var uri = request.RequestUri!;
            var response = uri.AbsolutePath.EndsWith("browse", StringComparison.Ordinal)
                ? "<script src=\"/assets/index-abc123.js\"></script>"
                : uri.AbsolutePath.Contains("/search", StringComparison.Ordinal) ? search
                : uri.AbsolutePath.Contains("/songs/", StringComparison.Ordinal)
                    ? """{"data":[{"id":"12345","attributes":{"extendedAssetUrls":{"enhancedHls":"https://example.test/manifest"},"audioTraits":["lossless"]}}]}"""
                : uri.Host == "example.test" ? $"#EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE={rate},BIT-DEPTH=16"
                : $"var token='eyJhbGciOiJFUzI1NiJ9.{payload}.sig';";
            if (uri.AbsolutePath.Contains("/v1/catalog/", StringComparison.Ordinal)) Assert.Contains($"/catalog/{storefront}/", uri.AbsolutePath);
            return Task.FromResult<string?>(response);
        }, storefront);

        var result = await resolver.ResolveAsync(CreateTrack(title, nativeArtist, nativeAlbum), CancellationToken.None);

        Assert.NotNull(result);
        Assert.Equal(rate, result.SampleRateHz);
        Assert.Equal(AudioFormatSource.CatalogManifest, result.Source);
    }

    [Fact]
    public async Task SearchBestMatchAsync_Issue3_PrefersTheRequestedAlbumBeforeAnotherMaster()
    {
        var resolver = CreateResolver((request, _) =>
        {
            var albumQuery = Uri.UnescapeDataString(request.RequestUri!.Query).Contains("Wanted Album", StringComparison.Ordinal);
            return Task.FromResult<string?>(BuildSearchResponse("Shared Song", "Same Artist", albumQuery ? "Wanted Album" : "Other Edition"));
        });
        var match = await resolver.SearchBestMatchAsync(CreateTrack("Shared Song", "Same Artist", "Wanted Album"), "fake-token", CancellationToken.None);

        Assert.NotNull(match);
        Assert.Equal("Wanted Album", match.Value.Album);
    }

    [Theory]
    [InlineData(null)] // Non-success HTTP responses are represented by null by SendAsync.
    [InlineData("   ")]
    [InlineData("{\"errors\":[{\"status\":\"429\"}]}")]
    [InlineData("{\"errors\":[{\"status\":\"503\"}],\"results\":{\"songs\":{\"data\":[]}}}")]
    [InlineData("{}")]
    [InlineData("[]")]
    [InlineData("{\"results\":null}")]
    [InlineData("{\"results\":{\"songs\":null}}")]
    [InlineData("{\"results\":{\"songs\":{}}}")]
    [InlineData("{\"results\":{\"songs\":{\"data\":{}}}}")]
    [InlineData("{\"results\":{\"songs\":{\"data\":[{}]}}}")]
    [InlineData("{\"results\":{\"songs\":{\"data\":[{\"id\":\"1\",\"attributes\":{}}]}}}")]
    [InlineData("{\"results\":{\"songs\":{\"data\":[null]}}}")]
    [InlineData("not json")]
    public async Task ResolveAsync_IncompleteSearch_DoesNotCacheNoMatchAndRetries(string? failedResponse)
    {
        var directory = Path.Combine(Path.GetTempPath(), "WindowsLosslessSwitcher.Tests", Guid.NewGuid().ToString("N"));
        try
        {
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var searches = 0;
            var failing = true;
            var resolver = new AppleMusicCatalogResolver(logger, store, (request, _) =>
            {
                if (request.RequestUri!.AbsolutePath.Contains("/search", StringComparison.Ordinal))
                {
                    searches++;
                    return Task.FromResult(failing ? failedResponse : BuildSearchResponse("Track", "Artist", "Album"));
                }

                return Task.FromResult<string?>(BuildResolutionResponse(request));
            }, "us");
            var track = CreateTrack("Track", "Artist");
            var key = FormatCacheKey.Create("us", track);

            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));
            Assert.False(store.TryGet(key, out _));
            var failedSearches = searches;
            Assert.True(failedSearches > 0);

            failing = false;
            var recovered = await resolver.ResolveAsync(track, CancellationToken.None);

            Assert.NotNull(recovered);
            Assert.Equal(44100, recovered.SampleRateHz);
            Assert.True(searches > failedSearches);
            Assert.True(store.TryGet(key, out var entry));
            Assert.False(entry!.NoMatch);
        }
        finally
        {
            if (Directory.Exists(directory)) Directory.Delete(directory, recursive: true);
        }
    }

    [Theory]
    [InlineData("{\"results\":{}}")]
    [InlineData("{\"results\":{\"songs\":{\"data\":[]}}}")]
    public async Task ResolveAsync_CompleteEmptySearch_CachesNoMatch(string response)
    {
        var directory = Path.Combine(Path.GetTempPath(), "WindowsLosslessSwitcher.Tests", Guid.NewGuid().ToString("N"));
        try
        {
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var searches = 0;
            var resolver = new AppleMusicCatalogResolver(logger, store, (request, _) =>
            {
                if (request.RequestUri!.AbsolutePath.Contains("/search", StringComparison.Ordinal))
                {
                    searches++;
                    return Task.FromResult<string?>(response);
                }

                return Task.FromResult<string?>(BuildResolutionResponse(request));
            }, "us");
            var track = CreateTrack("Track", "Artist");

            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));
            Assert.True(store.TryGet(FormatCacheKey.Create("us", track), out var entry));
            Assert.True(entry!.NoMatch);
            var completedSearches = searches;
            Assert.Null(await resolver.ResolveAsync(track, CancellationToken.None));
            Assert.Equal(completedSearches, searches);
        }
        finally
        {
            if (Directory.Exists(directory)) Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public async Task SearchBestMatchAsync_FailedQueryThenEmptyResults_IsNotAnAuthoritativeNoMatch()
    {
        var searches = 0;
        var resolver = CreateResolver((_, _) => Task.FromResult<string?>(
            ++searches == 1 ? null : "{\"results\":{\"songs\":{\"data\":[]}}}"));

        await Assert.ThrowsAsync<HttpRequestException>(() => resolver.SearchBestMatchAsync(
            CreateTrack("Track", "Artist"), "fake-token", CancellationToken.None));
        Assert.True(searches > 1);
    }

    [Fact]
    public async Task SearchBestMatchAsync_FailedQueryThenMatch_ReturnsMatch()
    {
        var searches = 0;
        var resolver = CreateResolver((_, _) => Task.FromResult<string?>(
            ++searches == 1 ? null : BuildSearchResponse("Track", "Artist", "Album")));

        var match = await resolver.SearchBestMatchAsync(CreateTrack("Track", "Artist"), "fake-token", CancellationToken.None);

        Assert.NotNull(match);
        Assert.Equal("Track", match.Value.Title);
        Assert.Equal(2, searches);
    }

    [Fact]
    public async Task SearchBestMatchAsync_MalformedItemBesideValidMatch_ReturnsMatch()
    {
        var response = BuildSearchResponse("Track", "Artist", "Album").Replace("\"data\":[", "\"data\":[null,", StringComparison.Ordinal);
        var resolver = CreateResolver((_, _) => Task.FromResult<string?>(response));

        var match = await resolver.SearchBestMatchAsync(CreateTrack("Track", "Artist"), "fake-token", CancellationToken.None);

        Assert.NotNull(match);
        Assert.Equal("12345", match.Value.Id);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task ResolveAsync_CancelledSearch_PropagatesCancellationAndDoesNotCacheNoMatch(bool senderThrows)
    {
        var directory = Path.Combine(Path.GetTempPath(), "WindowsLosslessSwitcher.Tests", Guid.NewGuid().ToString("N"));
        try
        {
            using var cancellation = new CancellationTokenSource();
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var resolver = new AppleMusicCatalogResolver(logger, store, (request, token) =>
            {
                if (request.RequestUri!.AbsolutePath.Contains("/search", StringComparison.Ordinal))
                {
                    cancellation.Cancel();
                    if (senderThrows) token.ThrowIfCancellationRequested();
                    return Task.FromResult<string?>("{\"results\":{}}");
                }

                return Task.FromResult<string?>(BuildResolutionResponse(request));
            }, "us");
            var track = CreateTrack("Track", "Artist");

            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => resolver.ResolveAsync(track, cancellation.Token));
            Assert.False(store.TryGet(FormatCacheKey.Create("us", track), out _));
        }
        finally
        {
            if (Directory.Exists(directory)) Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public async Task ResolveAsync_AlreadyCancelledCachedNoMatch_PropagatesCancellation()
    {
        var directory = Path.Combine(Path.GetTempPath(), "WindowsLosslessSwitcher.Tests", Guid.NewGuid().ToString("N"));
        try
        {
            var logger = new DiagnosticsLogger(directory);
            var store = new FormatCacheStore(Path.Combine(directory, "format-cache.json"), logger);
            var track = CreateTrack("Track", "Artist");
            Assert.True(store.StoreNoMatch(FormatCacheKey.Create("us", track)));
            var resolver = new AppleMusicCatalogResolver(logger, store, (_, _) =>
                throw new InvalidOperationException("A cancelled cache hit must not send a request."), "us");
            using var cancellation = new CancellationTokenSource();
            cancellation.Cancel();

            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => resolver.ResolveAsync(track, cancellation.Token));
        }
        finally
        {
            if (Directory.Exists(directory)) Directory.Delete(directory, recursive: true);
        }
    }

    private static string BuildResolutionResponse(HttpRequestMessage request)
    {
        var uri = request.RequestUri!;
        if (uri.AbsolutePath.EndsWith("browse", StringComparison.Ordinal))
            return "<script src=\"/assets/index-test.js\"></script>";
        if (uri.AbsolutePath.Contains("/songs/", StringComparison.Ordinal))
            return """{"data":[{"id":"12345","attributes":{"extendedAssetUrls":{"enhancedHls":"https://example.test/manifest"},"audioTraits":["lossless"]}}]}""";
        if (uri.Host == "example.test")
            return "#EXT-X-MEDIA:TYPE=AUDIO,SAMPLE-RATE=44100,BIT-DEPTH=16";
        var payload = Base64UrlEncode(JsonSerializer.Serialize(new { exp = DateTimeOffset.UtcNow.AddHours(6).ToUnixTimeSeconds() }));
        return $"var token='eyJhbGciOiJFUzI1NiJ9.{payload}.sig';";
    }

    private static AppleMusicCatalogResolver CreateResolver(
        Func<HttpRequestMessage, CancellationToken, Task<string?>> sendAsync) =>
        new(CreateLogger(), sendAsync, "us");

    private static DiagnosticsLogger CreateLogger() =>
        new(Path.Combine(Path.GetTempPath(), Guid.NewGuid().ToString("N")));

    private static TrackSnapshot CreateTrack(string title, string artist, string album = "Album") =>
        new(
            "AppleInc.AppleMusicWin_nzyj5cx40ttqa",
            null,
            title,
            artist,
            album,
            "test",
            DateTimeOffset.UtcNow);

    private static string BuildSearchResponse(string title, string artist, string album)
    {
        var data = new[]
        {
            new
            {
                id = "12345",
                attributes = new { name = title, artistName = artist, albumName = album },
            },
        };
        return JsonSerializer.Serialize(new
        {
            results = new { songs = new { data } },
        });
    }

    private static string Base64UrlEncode(string input)
    {
        var bytes = System.Text.Encoding.UTF8.GetBytes(input);
        return Convert.ToBase64String(bytes)
            .TrimEnd('=')
            .Replace('+', '-')
            .Replace('/', '_');
    }
}
