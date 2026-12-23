using System.Globalization;
using System.Net.Http;
using System.Text.Json;
using WindowsLosslessSwitcher.Abstractions;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

public sealed class AppleMusicCatalogResolver : IFormatResolver
{
    private static readonly HttpClient SharedHttpClient = CreateHttpClient();
    internal const string DefaultStorefront = "us";

    // Number of search results to request per query attempt. 25 gives enough breadth to find
    // live, deluxe, and remaster variants without requesting an excessively large payload.
    private const int SearchResultLimit = 25;

    // Minimum score required to accept a catalog match and treat the track as an Apple Music catalog
    // (cloud) track. Scoring breakdown: title exact=100, title contains=70; artist exact=50,
    // artist contains=35, artist overlaps=25; album exact=10, album contains=5. A score of 150
    // requires an exact title (100) AND an exact artist (50) — a confident "this is the same track"
    // match. The catalog runs first and is the authoritative cloud-vs-local test: weaker matches fall
    // through to the device-max resolver, so a local file with merely similar metadata is not treated
    // as the catalog track and instead plays at the device's highest format.
    // Bump FormatCacheStore.CatalogResolverVersion when this or related matching logic changes.
    private const int MinimumAcceptedScore = 150;

    private readonly DiagnosticsLogger _logger;
    private readonly FormatCacheStore? _formatCacheStore;
    private readonly Func<HttpRequestMessage, CancellationToken, Task<string?>> _sendAsync;
    private readonly string _storefront;
    private readonly object _tokenSync = new();
    private string? _developerToken;
    private DateTimeOffset _developerTokenExpiresAtUtc;

    public AppleMusicCatalogResolver(
        DiagnosticsLogger logger,
        FormatCacheStore? formatCacheStore = null,
        string? configuredStorefront = null)
        : this(logger, formatCacheStore, SendAsync, ResolveStorefront(configuredStorefront, logger))
    {
    }

    internal AppleMusicCatalogResolver(
        DiagnosticsLogger logger,
        Func<HttpRequestMessage, CancellationToken, Task<string?>> sendAsync,
        string storefront)
        : this(logger, null, sendAsync, storefront)
    {
    }

    internal AppleMusicCatalogResolver(
        DiagnosticsLogger logger,
        FormatCacheStore? formatCacheStore,
        Func<HttpRequestMessage, CancellationToken, Task<string?>> sendAsync,
        string storefront)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(storefront);
        _logger = logger;
        _formatCacheStore = formatCacheStore;
        _sendAsync = sendAsync;
        _storefront = storefront.Trim().ToLowerInvariant();
    }

    /// <summary>
    /// Resolves the Apple Music storefront: an explicit user override wins, otherwise the OS region,
    /// otherwise "us". Catalog availability and matching differ by storefront, so guessing "us" for a
    /// non-US listener can return different results (or none) for the track they are actually playing.
    /// </summary>
    internal static string ResolveStorefront(string? configuredStorefront, DiagnosticsLogger logger) =>
        ResolveStorefront(configuredStorefront, GetOsRegionCode, logger);

    internal static string ResolveStorefront(
        string? configuredStorefront,
        Func<string?> getOsRegionCode,
        DiagnosticsLogger logger)
    {
        if (!string.IsNullOrWhiteSpace(configuredStorefront))
        {
            var configured = configuredStorefront.Trim().ToLowerInvariant();
            if (IsPlausibleStorefront(configured))
            {
                logger.Info($"Catalog resolver storefront '{configured}' (source: configured override).");
                return configured;
            }

            logger.Warn(
                $"Configured storefront '{configuredStorefront}' is not a two-letter country code; " +
                "falling back to region detection.");
        }

        try
        {
            var region = getOsRegionCode();
            if (!string.IsNullOrWhiteSpace(region))
            {
                var detected = region.Trim().ToLowerInvariant();
                if (IsPlausibleStorefront(detected))
                {
                    logger.Info($"Catalog resolver storefront '{detected}' (source: OS region).");
                    return detected;
                }

                // TwoLetterISORegionName is not always alpha-2: regional formats like es-419
                // yield UN M.49 numeric codes, and invariant globalization yields "IV".
                logger.Warn($"OS region '{region}' is not a usable storefront; falling back to 'us'.");
            }
        }
        catch (Exception ex)
        {
            logger.Warn($"Catalog resolver storefront detection from OS region failed: {ex.Message}");
        }

        logger.Info("Catalog resolver storefront 'us' (source: default).");
        return "us";
    }

    // The storefront is interpolated into request paths, so constrain it to exactly two ASCII
    // letters — anything else (M.49 numeric codes, invariant-mode "IV" is shaped fine but a path
    // fragment from a hand-edited settings file is not) must not reach a URL.
    private static bool IsPlausibleStorefront(string value) =>
        value.Length == 2 && value.All(char.IsAsciiLetterLower);

    private static string? GetOsRegionCode() => RegionInfo.CurrentRegion.TwoLetterISORegionName;

    public string Name => "AppleMusicCatalogResolver";

    /// <summary>
    /// True when catalog resolutions are persisted to a format cache store as a side effect.
    /// FormatCacheVerificationService requires a resolver where this is false.
    /// </summary>
    internal bool WritesToCacheStore => _formatCacheStore is not null;

    /// <summary>
    /// The resolved storefront this instance searches. Cache keys are storefront-scoped, so the
    /// cache reader must be constructed with this exact value — a mismatch silently misses on
    /// every lookup while the writer files entries the reader never sees.
    /// </summary>
    internal string Storefront => _storefront;

    public async Task<ResolvedAudioFormat?> ResolveAsync(TrackSnapshot track, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        if (string.IsNullOrWhiteSpace(track.Title) || string.IsNullOrWhiteSpace(track.Artist))
        {
            return null;
        }

        try
        {
            return await ResolveInternalAsync(track, cancellationToken);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            throw;
        }
        catch (Exception ex) when (ex is HttpRequestException or OperationCanceledException)
        {
            _logger.Warn($"Catalog resolver failed for {track.UniqueKey}: {ex.Message}");
            return null;
        }
    }

    // How long a cached no-match suppresses the catalog search for a track. Local files never
    // match, but tracks do get added to Apple Music, so the search re-runs occasionally.
    internal static TimeSpan NoMatchRetryInterval { get; set; } = TimeSpan.FromDays(30);

    private async Task<ResolvedAudioFormat?> ResolveInternalAsync(TrackSnapshot track, CancellationToken cancellationToken)
    {
        var normalizedTrack = AppleMusicTrackMetadataNormalizer.NormalizeSnapshot(track);

        // A cached no-match (typically a local file) skips the whole lookup: searching the
        // catalog on every replay of a track that is known not to be there wastes seconds of
        // resolution time and network traffic. The entry expires so newly published tracks are
        // eventually found. A future timestamp can survive a clock correction; it is
        // not a fresh lookup and must not suppress searches until that date arrives.
        var cacheKey = _formatCacheStore is null ? null : FormatCacheKey.Create(_storefront, normalizedTrack);
        var now = DateTimeOffset.UtcNow;
        if (cacheKey is not null &&
            _formatCacheStore!.TryGet(cacheKey, out var cachedEntry) &&
            cachedEntry is { NoMatch: true } &&
            cachedEntry.LastVerifiedAtUtc <= now &&
            now - cachedEntry.LastVerifiedAtUtc < NoMatchRetryInterval)
        {
            _logger.Verbose(
                $"Skipping catalog lookup for {normalizedTrack.UniqueKey}: cached no-match from {cachedEntry.LastVerifiedAtUtc:u}.");
            return null;
        }

        var developerToken = await GetDeveloperTokenAsync(cancellationToken);
        if (string.IsNullOrWhiteSpace(developerToken))
        {
            return null;
        }

        var bestMatch = await SearchBestMatchAsync(normalizedTrack, developerToken, cancellationToken);
        if (bestMatch is null)
        {
            _logger.Info($"Catalog resolver found no Apple Music match for {normalizedTrack.UniqueKey}.");
            // The search completed against a live catalog and found nothing — a durable outcome
            // worth caching. (Transient failures throw and never reach this point.)
            if (cacheKey is not null)
            {
                _formatCacheStore!.StoreNoMatch(cacheKey);
            }

            return null;
        }

        var matchedSong = bestMatch.Value;
        var song = await GetSongDetailAsync(matchedSong.Id, developerToken, cancellationToken);
        if (song is null)
        {
            // Ambiguous: could be a transient fetch failure rather than "no manifest" — do not
            // cache a negative for it.
            _logger.Info($"Catalog resolver found no enhanced HLS manifest for {normalizedTrack.UniqueKey}.");
            return null;
        }

        var songDetail = song.Value;
        if (string.IsNullOrWhiteSpace(songDetail.EnhancedHlsUrl))
        {
            // The catalog affirmatively says this song has no lossless manifest — durable.
            _logger.Info($"Catalog resolver found no enhanced HLS manifest for {normalizedTrack.UniqueKey}.");
            if (cacheKey is not null)
            {
                _formatCacheStore!.StoreNoMatch(cacheKey);
            }

            return null;
        }

        var manifest = await FetchStringAsync(songDetail.EnhancedHlsUrl, null, cancellationToken);
        if (string.IsNullOrWhiteSpace(manifest) ||
            !TryGetHighestLosslessVariant(manifest, out var sampleRateHz, out var bitDepth))
        {
            return null;
        }

        _logger.Info(
            $"Catalog resolver matched {songDetail.Id} for {normalizedTrack.UniqueKey}: {bitDepth}/{sampleRateHz} " +
            $"({string.Join(", ", songDetail.AudioTraits)}).");

        var resolved = new ResolvedAudioFormat(
            sampleRateHz,
            bitDepth,
            ResolutionConfidence.Exact,
            AudioFormatSource.CatalogManifest,
            $"Catalog manifest: {bitDepth}/{sampleRateHz / 1000.0:0.###}")
        {
            ObservedAtUtc = DateTimeOffset.UtcNow,
            CatalogSongId = songDetail.Id,
        };

        // Cache successful lookups immediately so results aren't lost if track processing
        // is cancelled (e.g., the user skips the track) before it reaches the coordinator.
        if (cacheKey is not null)
        {
            _formatCacheStore!.Store(cacheKey, resolved);
        }
        return resolved;
    }

    internal async Task<string?> GetDeveloperTokenAsync(CancellationToken cancellationToken)
    {
        lock (_tokenSync)
        {
            if (!string.IsNullOrWhiteSpace(_developerToken) &&
                _developerTokenExpiresAtUtc > DateTimeOffset.UtcNow.AddMinutes(5))
            {
                return _developerToken;
            }
        }

        // Every failure below is logged: an unacquirable token disables catalog resolution for all
        // tracks (they land on the conservative fallback), so it must never fail silently — most
        // likely cause is a storefront with no music.apple.com presence.
        var browseHtml = await FetchStringAsync($"https://music.apple.com/{_storefront}/browse", null, cancellationToken);
        if (string.IsNullOrWhiteSpace(browseHtml))
        {
            _logger.Warn(
                $"Developer token unavailable: the '{_storefront}' storefront browse page did not load; " +
                "catalog resolution is disabled until it does.");
            return null;
        }

        var scriptMatch = System.Text.RegularExpressions.Regex.Match(
            browseHtml,
            "src=\"(?<path>/assets/index[^\"']+\\.js)\"",
            System.Text.RegularExpressions.RegexOptions.IgnoreCase);
        if (!scriptMatch.Success)
        {
            _logger.Warn($"Developer token unavailable: no bundle script found on the '{_storefront}' browse page.");
            return null;
        }

        var scriptUrl = $"https://music.apple.com{scriptMatch.Groups["path"].Value}";
        var scriptContent = await FetchStringAsync(scriptUrl, null, cancellationToken);
        if (string.IsNullOrWhiteSpace(scriptContent))
        {
            _logger.Warn("Developer token unavailable: the Apple Music bundle script did not load.");
            return null;
        }

        var tokenMatch = System.Text.RegularExpressions.Regex.Match(
            scriptContent,
            @"eyJ[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+");
        if (!tokenMatch.Success)
        {
            _logger.Warn("Developer token unavailable: no token found in the Apple Music bundle script.");
            return null;
        }

        var token = tokenMatch.Value;
        var expiresAtUtc = TryParseJwtExpiryUtc(token, out var parsedExpiryUtc)
            ? parsedExpiryUtc
            : DateTimeOffset.UtcNow.AddHours(6);

        lock (_tokenSync)
        {
            _developerToken = token;
            _developerTokenExpiresAtUtc = expiresAtUtc;
        }

        return token;
    }

    internal async Task<CatalogSongMatch?> SearchBestMatchAsync(
        TrackSnapshot track,
        string developerToken,
        CancellationToken cancellationToken)
    {
        CatalogSongMatch? bestMatch = null;
        var searchIncomplete = false;
        _logger.Verbose(
            $"Catalog resolver searching storefront '{_storefront}' for {track.UniqueKey}: " +
            $"title='{track.Title}', artist='{track.Artist}', album='{track.Album}'.");
        foreach (var attempt in BuildSearchAttempts(track))
        {
            var query = Uri.EscapeDataString(attempt.Query);
            var url = $"https://amp-api.music.apple.com/v1/catalog/{_storefront}/search?term={query}&types=songs&limit={SearchResultLimit}";
            var json = await FetchStringAsync(
                url,
                new Dictionary<string, string>
                {
                    ["Authorization"] = $"Bearer {developerToken}",
                    ["Origin"] = "https://music.apple.com",
                },
                cancellationToken);
            if (string.IsNullOrWhiteSpace(json))
            {
                searchIncomplete = true;
                _logger.Verbose($"Catalog resolver query '{attempt.Name}' (term='{attempt.Query}') returned no response for {track.UniqueKey}.");
                continue;
            }

            if (!TryReadSearchResults(json, out var matches))
            {
                searchIncomplete = true;
                _logger.Verbose($"Catalog resolver query '{attempt.Name}' returned an incomplete or unusable response for {track.UniqueKey}.");
            }

            // Score every raw result up front so we can log the top candidates with their scores —
            // including negative (hard-rejected) ones. Without this, a 100% miss is indistinguishable
            // from "Apple returned nothing", which is exactly what we need to tell apart.
            var rawCandidates = new List<(CatalogSongMatch Match, int Score)>();
            foreach (var match in matches)
            {
                rawCandidates.Add((match, ScoreMatch(track, match.Title, match.Artist, match.Album)));
            }

            var topCandidates = rawCandidates
                .OrderByDescending(candidate => candidate.Score)
                .Take(3)
                .Select(candidate =>
                    $"\"{candidate.Match.Title}\" / \"{candidate.Match.Artist}\" / \"{candidate.Match.Album}\" (score={candidate.Score})");
            _logger.Verbose(
                $"Catalog resolver query '{attempt.Name}' (term='{attempt.Query}') returned {matches.Count} usable result(s) for {track.UniqueKey}; " +
                $"top: {(rawCandidates.Count == 0 ? "none" : string.Join("; ", topCandidates))}.");

            CatalogSongMatch? bestAttemptMatch = null;
            foreach (var (match, score) in rawCandidates)
            {
                if (score < 0)
                {
                    continue;
                }

                var candidate = match with { Score = score };
                if (bestAttemptMatch is null || candidate.CompareTo(bestAttemptMatch.Value) > 0)
                {
                    bestAttemptMatch = candidate;
                }
            }

            if (bestAttemptMatch is null)
            {
                _logger.Verbose($"Catalog resolver query '{attempt.Name}' returned no scored candidates for {track.UniqueKey}.");
                continue;
            }

            _logger.Verbose(
                $"Catalog resolver query '{attempt.Name}' best candidate for {track.UniqueKey}: " +
                $"{bestAttemptMatch.Value.Title} / {bestAttemptMatch.Value.Artist} (score={bestAttemptMatch.Value.Score}).");

            // A same-title recording on another edition can carry a different master. When
            // album metadata is available, let later album-specific queries improve a merely
            // title/artist match before accepting it (issue #3). Retain it as a fallback.
            if (bestAttemptMatch.Value.Score >= MinimumAcceptedScore &&
                (string.IsNullOrWhiteSpace(track.Album) || bestAttemptMatch.Value.Score >= 160))
            {
                return bestAttemptMatch;
            }

            if (bestMatch is null || bestAttemptMatch.Value.CompareTo(bestMatch.Value) > 0)
            {
                bestMatch = bestAttemptMatch;
            }
        }

        if (bestMatch is { Score: >= MinimumAcceptedScore })
        {
            return bestMatch;
        }

        if (bestMatch is not null)
        {
            _logger.Info(
                $"Catalog resolver rejected best candidate for {track.UniqueKey}: " +
                $"{bestMatch.Value.Title} / {bestMatch.Value.Artist} (score={bestMatch.Value.Score}, required={MinimumAcceptedScore}).");
        }

        if (searchIncomplete)
        {
            // A failed query may have contained the recording we needed. Keep it retryable rather
            // than persisting a 30-day no-match, while still accepting matches from usable queries.
            throw new HttpRequestException("Catalog search did not complete successfully.");
        }

        return null;
    }

    private static bool TryReadSearchResults(string json, out List<CatalogSongMatch> matches)
    {
        matches = new List<CatalogSongMatch>();
        try
        {
            using var document = JsonDocument.Parse(json);
            var root = document.RootElement;
            if (root.ValueKind != JsonValueKind.Object ||
                !root.TryGetProperty("results", out var results) ||
                results.ValueKind != JsonValueKind.Object)
            {
                return false;
            }

            var complete = !root.TryGetProperty("errors", out _);
            // Apple may omit the songs section entirely for a successful empty search.
            if (!results.TryGetProperty("songs", out var songs))
            {
                return complete && !results.EnumerateObject().Any();
            }

            if (songs.ValueKind != JsonValueKind.Object ||
                !songs.TryGetProperty("data", out var data) || data.ValueKind != JsonValueKind.Array)
            {
                return false;
            }

            foreach (var item in data.EnumerateArray())
            {
                try
                {
                    var match = CatalogSongMatch.FromJson(item);
                    if (match is null || string.IsNullOrWhiteSpace(match.Value.Id) ||
                        string.IsNullOrWhiteSpace(match.Value.Title) || string.IsNullOrWhiteSpace(match.Value.Artist))
                    {
                        complete = false;
                        continue;
                    }

                    matches.Add(match.Value);
                }
                catch (InvalidOperationException)
                {
                    // A malformed item must not hide a valid match elsewhere in this response.
                    complete = false;
                }
            }

            return complete;
        }
        catch (JsonException)
        {
            return false;
        }
    }

    internal async Task<CatalogSongDetail?> GetSongDetailAsync(
        string songId,
        string developerToken,
        CancellationToken cancellationToken)
    {
        var url = $"https://amp-api.music.apple.com/v1/catalog/{_storefront}/songs/{songId}?extend=extendedAssetUrls";
        var json = await FetchStringAsync(
            url,
            new Dictionary<string, string>
            {
                ["Authorization"] = $"Bearer {developerToken}",
                ["Origin"] = "https://music.apple.com",
            },
            cancellationToken);
        if (string.IsNullOrWhiteSpace(json))
        {
            return null;
        }

        using var document = JsonDocument.Parse(json);
        if (!document.RootElement.TryGetProperty("data", out var data) || data.GetArrayLength() == 0)
        {
            return null;
        }

        return CatalogSongDetail.FromJson(data[0]);
    }

    internal static bool TryGetHighestLosslessVariant(string manifest, out int sampleRateHz, out int bitDepth)
    {
        sampleRateHz = 0;
        bitDepth = 0;

        foreach (var line in manifest.Split('\n', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
        {
            if (!line.StartsWith("#EXT-X-MEDIA:TYPE=AUDIO", StringComparison.Ordinal) ||
                line.IndexOf("SAMPLE-RATE=", StringComparison.OrdinalIgnoreCase) < 0 ||
                line.IndexOf("BIT-DEPTH=", StringComparison.OrdinalIgnoreCase) < 0)
            {
                continue;
            }

            var sampleRate = TryParseManifestAttribute(line, "SAMPLE-RATE");
            var depth = TryParseManifestAttribute(line, "BIT-DEPTH");
            if (sampleRate is null || depth is null)
            {
                continue;
            }

            if (sampleRate > sampleRateHz || (sampleRate == sampleRateHz && depth > bitDepth))
            {
                sampleRateHz = sampleRate.Value;
                bitDepth = depth.Value;
            }
        }

        return sampleRateHz > 0 && bitDepth > 0;
    }

    private async Task<string?> FetchStringAsync(
        string url,
        IReadOnlyDictionary<string, string>? headers,
        CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(HttpMethod.Get, url);
        if (headers is not null)
        {
            foreach (var pair in headers)
            {
                request.Headers.TryAddWithoutValidation(pair.Key, pair.Value);
            }
        }

        var response = await _sendAsync(request, cancellationToken);
        cancellationToken.ThrowIfCancellationRequested();
        return response;
    }

    private static async Task<string?> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
    {
        using var response = await SharedHttpClient.SendAsync(request, cancellationToken);
        if (!response.IsSuccessStatusCode)
        {
            return null;
        }

        return await response.Content.ReadAsStringAsync(cancellationToken);
    }

    private static HttpClient CreateHttpClient()
    {
        var client = new HttpClient
        {
            Timeout = TimeSpan.FromSeconds(10),
        };
        client.DefaultRequestHeaders.TryAddWithoutValidation("User-Agent", "WindowsLosslessSwitcher/1.0");
        return client;
    }

    private static bool TryParseJwtExpiryUtc(string token, out DateTimeOffset expiresAtUtc)
    {
        expiresAtUtc = default;
        var segments = token.Split('.');
        if (segments.Length < 2)
        {
            return false;
        }

        try
        {
            var payloadBytes = Convert.FromBase64String(PadBase64(segments[1].Replace('-', '+').Replace('_', '/')));
            using var document = JsonDocument.Parse(payloadBytes);
            if (!document.RootElement.TryGetProperty("exp", out var expElement))
            {
                return false;
            }

            expiresAtUtc = DateTimeOffset.FromUnixTimeSeconds(expElement.GetInt64());
            return true;
        }
        catch
        {
            return false;
        }
    }

    private static string PadBase64(string value)
    {
        var remainder = value.Length % 4;
        return remainder == 0 ? value : value.PadRight(value.Length + (4 - remainder), '=');
    }

    private static int? TryParseManifestAttribute(string line, string name)
    {
        var match = System.Text.RegularExpressions.Regex.Match(
            line,
            $"{name}=(?<value>\\d+)",
            System.Text.RegularExpressions.RegexOptions.IgnoreCase);
        return match.Success && int.TryParse(match.Groups["value"].Value, out var value)
            ? value
            : null;
    }

    private static int ScoreMatch(TrackSnapshot track, string title, string artist, string album)
    {
        var titleScore = ScoreTitle(track.Title, title);
        if (titleScore < 0)
        {
            return -1;
        }

        // Classical tracks arrive with the COMPOSER in the artist field and "<performers> — <album>"
        // packed into the album field, whereas Apple's catalog lists the PERFORMERS as the artist.
        // So score the candidate's artist against either the (composer) artist field or the
        // performers parsed from the album, and score the album against either the whole field or its
        // album part. This stays strictly exact and recording-specific: a different recording has
        // different performers (and album) and will not reach MinimumAcceptedScore.
        var hasPerformers = AppleMusicTrackMetadataNormalizer.TrySplitOnDashSeparator(
            track.Album, out var performers, out var albumPart);

        var artistScore = Math.Max(
            ScoreArtist(track.Artist, artist),
            hasPerformers ? ScoreArtist(performers, artist) : -1);
        if (artistScore < 0)
        {
            return -1;
        }

        var albumScore = Math.Max(
            ScoreAlbum(track.Album, album),
            hasPerformers ? ScoreAlbum(albumPart, album) : 0);

        return titleScore + artistScore + albumScore;
    }

    private static int ScoreTitle(string? expected, string? actual)
    {
        var normalizedExpected = AppleMusicTrackMetadataNormalizer.NormalizeForComparison(expected);
        var normalizedActual = AppleMusicTrackMetadataNormalizer.NormalizeForComparison(actual);
        if (string.IsNullOrEmpty(normalizedExpected) || string.IsNullOrEmpty(normalizedActual))
        {
            return -1;
        }

        if (normalizedExpected == normalizedActual)
        {
            return 100;
        }

        return normalizedExpected.Contains(normalizedActual, StringComparison.Ordinal) ||
               normalizedActual.Contains(normalizedExpected, StringComparison.Ordinal)
            ? 70
            : -1;
    }

    private static int ScoreArtist(string? expected, string? actual)
    {
        var normalizedExpected = AppleMusicTrackMetadataNormalizer.NormalizeForComparison(expected);
        var normalizedActual = AppleMusicTrackMetadataNormalizer.NormalizeForComparison(actual);
        if (string.IsNullOrEmpty(normalizedExpected) || string.IsNullOrEmpty(normalizedActual))
        {
            return -1;
        }

        var expectedCredits = NormalizeArtistCredits(expected);
        var actualCredits = NormalizeArtistCredits(actual);
        if (normalizedExpected == normalizedActual || expectedCredits.SetEquals(actualCredits))
        {
            return 50;
        }

        if (normalizedExpected.Contains(normalizedActual, StringComparison.Ordinal) ||
            normalizedActual.Contains(normalizedExpected, StringComparison.Ordinal))
        {
            return 35;
        }

        return expectedCredits.Overlaps(actualCredits) ? 25 : -1;
    }

    private static HashSet<string> NormalizeArtistCredits(string? artist) =>
        AppleMusicTrackMetadataNormalizer.SplitArtists(artist)
            .Select(credit => credit switch
            {
                // Verified stage-name equivalence, not general transliteration. Keep aliases
                // scoped to complete artist credits so unrelated names cannot match by substring.
                // Primary source: https://www.jvcmusic.co.jp/-/Profile/A027029.html
                "苺りなはむ" => "ichigorinahamu",
                _ => credit,
            })
            .ToHashSet(StringComparer.Ordinal);

    private static int ScoreAlbum(string? expected, string? actual)
    {
        var normalizedExpected = AppleMusicTrackMetadataNormalizer.NormalizeForComparison(expected);
        var normalizedActual = AppleMusicTrackMetadataNormalizer.NormalizeForComparison(actual);
        if (string.IsNullOrEmpty(normalizedExpected) || string.IsNullOrEmpty(normalizedActual))
        {
            return 0;
        }

        if (normalizedExpected == normalizedActual)
        {
            return 10;
        }

        return normalizedExpected.Contains(normalizedActual, StringComparison.Ordinal) ||
               normalizedActual.Contains(normalizedExpected, StringComparison.Ordinal)
            ? 5
            : 0;
    }

    private static IReadOnlyList<CatalogSearchAttempt> BuildSearchAttempts(TrackSnapshot track)
    {
        var normalized = AppleMusicTrackMetadataNormalizer.Normalize(track.Title, track.Artist, track.Album);
        var attempts = new List<CatalogSearchAttempt>();
        AddAttempt("title-primary-artist", $"{normalized.Title} {normalized.PrimaryArtist}");
        AddAttempt("title-artist", $"{normalized.Title} {normalized.Artist}");
        AddAttempt("title-album", $"{normalized.Title} {normalized.Album}");
        AddAttempt("title-only", normalized.Title);
        return attempts;

        void AddAttempt(string name, string query)
        {
            var trimmedQuery = query.Trim();
            if (string.IsNullOrWhiteSpace(trimmedQuery) ||
                attempts.Any(existing => string.Equals(existing.Query, trimmedQuery, StringComparison.OrdinalIgnoreCase)))
            {
                return;
            }

            attempts.Add(new CatalogSearchAttempt(name, trimmedQuery));
        }
    }

    internal readonly record struct CatalogSongMatch(
        string Id,
        string Title,
        string Artist,
        string Album,
        int Score)
    {
        public int CompareTo(CatalogSongMatch other)
        {
            return Score.CompareTo(other.Score);
        }

        public static CatalogSongMatch? FromJson(JsonElement element)
        {
            if (!element.TryGetProperty("id", out var idElement) ||
                !element.TryGetProperty("attributes", out var attributes))
            {
                return null;
            }

            return new CatalogSongMatch(
                idElement.GetString() ?? string.Empty,
                attributes.TryGetProperty("name", out var nameElement) ? nameElement.GetString() ?? string.Empty : string.Empty,
                attributes.TryGetProperty("artistName", out var artistElement) ? artistElement.GetString() ?? string.Empty : string.Empty,
                attributes.TryGetProperty("albumName", out var albumElement) ? albumElement.GetString() ?? string.Empty : string.Empty,
                0);
        }
    }

    internal readonly record struct CatalogSongDetail(
        string Id,
        string EnhancedHlsUrl,
        IReadOnlyList<string> AudioTraits)
    {
        public static CatalogSongDetail? FromJson(JsonElement element)
        {
            if (!element.TryGetProperty("id", out var idElement) ||
                !element.TryGetProperty("attributes", out var attributes))
            {
                return null;
            }

            var traits = Array.Empty<string>();
            if (attributes.TryGetProperty("audioTraits", out var audioTraitsElement) &&
                audioTraitsElement.ValueKind == JsonValueKind.Array)
            {
                traits = audioTraitsElement
                    .EnumerateArray()
                    .Select(item => item.GetString() ?? string.Empty)
                    .Where(value => !string.IsNullOrWhiteSpace(value))
                    .ToArray();
            }

            var enhancedHlsUrl = string.Empty;
            if (attributes.TryGetProperty("extendedAssetUrls", out var extendedAssetUrls) &&
                extendedAssetUrls.TryGetProperty("enhancedHls", out var enhancedHlsElement))
            {
                enhancedHlsUrl = enhancedHlsElement.GetString() ?? string.Empty;
            }

            return new CatalogSongDetail(idElement.GetString() ?? string.Empty, enhancedHlsUrl, traits);
        }
    }

    internal readonly record struct CatalogSearchAttempt(string Name, string Query);
}
