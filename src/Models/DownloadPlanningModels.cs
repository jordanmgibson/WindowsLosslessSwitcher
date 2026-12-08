using System.Text.Json.Serialization;

namespace WindowsLosslessSwitcher.Models;

public enum DownloadPlanningCodec { Aac, Alac }
public enum DownloadPlanningCeiling { HighQuality, Lossless, HiResLossless }
public enum DownloadPlanningNetwork { Unknown, Offline, Other, WifiMetered, WifiUnmetered }
public enum DownloadPlanningSession { Unknown, Authenticated, ReauthenticationRequired }

/// <summary>Encoding metadata, never a claim about mastering, entitlement or audibility.</summary>
public sealed record DownloadPlanningQuality(DownloadPlanningCodec Codec, int BitDepth = 0, int SampleRateHz = 0, int AacKbps = 0)
{
    [JsonIgnore]
    public bool IsValid => Codec switch
    {
        DownloadPlanningCodec.Aac => BitDepth == 0 && SampleRateHz == 0 && AacKbps is > 0 and <= 256,
        DownloadPlanningCodec.Alac => BitDepth is 16 or 24 && SampleRateHz is 44100 or 48000 or 88200 or 96000 or 176400 or 192000 && AacKbps == 0,
        _ => false,
    };

    public bool Improves(DownloadPlanningQuality previous) => IsValid && previous.IsValid &&
        (Codec == DownloadPlanningCodec.Alac && previous.Codec == DownloadPlanningCodec.Aac ||
         Codec == DownloadPlanningCodec.Aac && previous.Codec == DownloadPlanningCodec.Aac && AacKbps > previous.AacKbps ||
         Codec == DownloadPlanningCodec.Alac && previous.Codec == DownloadPlanningCodec.Alac &&
         BitDepth >= previous.BitDepth && SampleRateHz >= previous.SampleRateHz &&
         (BitDepth > previous.BitDepth || SampleRateHz > previous.SampleRateHz));

    public bool PermittedBy(DownloadPlanningCeiling ceiling) => IsValid && Enum.IsDefined(ceiling) &&
        (Codec == DownloadPlanningCodec.Aac || ceiling == DownloadPlanningCeiling.HiResLossless ||
         ceiling == DownloadPlanningCeiling.Lossless && SampleRateHz <= 48000);

    public override string ToString() => Codec == DownloadPlanningCodec.Alac
        ? $"ALAC {BitDepth}-bit / {SampleRateHz / 1000d:0.##} kHz" : $"AAC {AacKbps} kbps";
}

/// <summary>Opaque local binding; account scope is never an email, token or purchase-owner claim.</summary>
public sealed record DownloadPlanningIdentity(string AccountScope, string LibraryId, string CatalogId, string Storefront)
{
    [JsonIgnore]
    public bool IsValid => Opaque(AccountScope, 128) && Opaque(LibraryId, 128) &&
        CatalogId is { Length: > 0 and <= 32 } && CatalogId.All(char.IsAsciiDigit) && Opaque(Storefront, 16);

    private static bool Opaque(string? value, int limit) => value is { Length: > 0 } && value.Length <= limit &&
        value.All(c => char.IsAsciiLetterOrDigit(c) || c is '_' or '.' or '-');
}

public sealed record DownloadPlanningCandidate(DownloadPlanningIdentity Identity, DownloadPlanningQuality Quality, bool StereoVariantVerified);

/// <summary>Trusted adapters must collect these facts; a queue or catalog badge cannot create them.</summary>
public sealed record DownloadPlanningEvidence(DownloadPlanningIdentity Identity, DateTimeOffset ObservedAt,
    bool IdentityVerified, DownloadPlanningSession Session, bool AccountBoundCloudAccessVerified,
    DownloadPlanningNetwork Network, bool? CurrentlyPlaying, bool? Downloaded, DownloadPlanningQuality? LocalQuality);

public sealed record DownloadPlanningRequest(DownloadPlanningIdentity Identity, DownloadPlanningCeiling Ceiling,
    DownloadPlanningEvidence Evidence, IReadOnlyList<DownloadPlanningCandidate> Candidates,
    bool AllowMeteredWifi = false, bool RequireUnmeteredWifi = false);

public enum DownloadPlanningDecision
{
    ReadyForIntent, InvalidInput, IdentityUnverified, IdentityChanged, StaleEvidence,
    SessionUnknown, ReauthenticationRequired, CloudAccessUnverified, NetworkUnknown,
    WifiRequired, UnmeteredWifiRequired, PlaybackUnknown, CurrentlyPlaying,
    LocalStateUnknown, LocalQualityUnknown, NoVerifiedVariant, NoImprovement, ChoiceRequired,
}

public sealed record DownloadPlanningResult(DownloadPlanningDecision Decision, DownloadPlanningQuality? TargetQuality, string Message)
{
    [JsonIgnore]
    public bool CanEnqueue => Decision == DownloadPlanningDecision.ReadyForIntent && TargetQuality is not null;
}

public enum DownloadPlanningIntentState { Pending, Paused, Cancelled, InFlight, Uncertain }

/// <summary>Local intent only. Paused/cancelled never asserts that an Apple backend operation stopped.</summary>
public sealed record DownloadPlanningIntent(Guid Id, DownloadPlanningIdentity Identity,
    DownloadPlanningQuality TargetQuality, DownloadPlanningQuality? PreviousQuality,
    bool RequireUnmeteredWifi, DownloadPlanningIntentState State, DateTimeOffset CreatedAt,
    DateTimeOffset UpdatedAt, Guid? AttemptId = null);

public sealed record DownloadPlanningSnapshot(int Version, long Revision, IReadOnlyList<DownloadPlanningIntent> Jobs);
