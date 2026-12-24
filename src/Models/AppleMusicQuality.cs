namespace WindowsLosslessSwitcher.Models;

public enum AppleMusicQualityTarget { Streaming, Download }
public enum AppleMusicQualityTier { HighQuality, Lossless, HiResLossless }
public enum AppleMusicProcessingToggle { Unknown, Off, On }
public enum AppleMusicAtmosPreference { Unknown, Off, Automatic, AlwaysOn }

/// <summary>Observed preferences only. These never establish track processing or PCM preservation.</summary>
public sealed record AppleMusicProcessingPreferences(
    AppleMusicProcessingToggle SoundCheck = AppleMusicProcessingToggle.Unknown,
    AppleMusicProcessingToggle SoundEnhancer = AppleMusicProcessingToggle.Unknown,
    AppleMusicProcessingToggle Crossfade = AppleMusicProcessingToggle.Unknown,
    AppleMusicAtmosPreference DolbyAtmos = AppleMusicAtmosPreference.Unknown)
{
    public bool Complete => SoundCheck is AppleMusicProcessingToggle.Off or AppleMusicProcessingToggle.On &&
        SoundEnhancer is AppleMusicProcessingToggle.Off or AppleMusicProcessingToggle.On &&
        Crossfade is AppleMusicProcessingToggle.Off or AppleMusicProcessingToggle.On &&
        DolbyAtmos is AppleMusicAtmosPreference.Off or AppleMusicAtmosPreference.Automatic or AppleMusicAtmosPreference.AlwaysOn;
    public bool EnabledPreferenceObserved => SoundCheck == AppleMusicProcessingToggle.On ||
        SoundEnhancer == AppleMusicProcessingToggle.On || Crossfade == AppleMusicProcessingToggle.On ||
        DolbyAtmos is AppleMusicAtmosPreference.Automatic or AppleMusicAtmosPreference.AlwaysOn;
    public bool CouldChangePcm => EnabledPreferenceObserved || !Complete;
    public bool PcmPreservationVerified => false;
    public bool BitPerfectVerified => false;
    public string DisplayLabel => EnabledPreferenceObserved ? "Processing preference enabled" :
        Complete ? "Listed processing off (unverified)" : "Processing preferences unknown";
}

/// <summary>Exact raw selector text is retained independently of the Lossless audio toggle.</summary>
public sealed record AppleMusicQualitySnapshot(
    int ProcessId, long ProcessStartedUtcTicks, string Streaming, string Download, bool LosslessEnabled)
{
    public AppleMusicProcessingPreferences Processing { get; init; } = new();
    public bool SameSettings(AppleMusicQualitySnapshot? other) => other is not null &&
        Streaming == other.Streaming && Download == other.Download && LosslessEnabled == other.LosslessEnabled;

    // For a single write (preview, mutation and read-back), the process must also match.
    public bool SameQualityState(AppleMusicQualitySnapshot? other) => other is not null &&
        ProcessId == other.ProcessId && ProcessStartedUtcTicks == other.ProcessStartedUtcTicks && SameSettings(other);
}

public sealed class AppleMusicQualityPreview
{
    internal AppleMusicQualityPreview(AppleMusicQualitySnapshot before, AppleMusicQualitySnapshot expected,
        AppleMusicQualityTarget target, AppleMusicQualityTier tier)
        => (Before, Expected, Target, Tier) = (before, expected, target, tier);
    public AppleMusicQualitySnapshot Before { get; }
    public AppleMusicQualitySnapshot Expected { get; }
    public AppleMusicQualityTarget Target { get; }
    public AppleMusicQualityTier Tier { get; }
    public bool ChangesSettings => !Before.SameQualityState(Expected);
}

/// <summary>A worker request is executed in a disposable child process; no UIA calls run in the app.</summary>
public sealed record AppleMusicQualityWorkerRequest(AppleMusicQualitySnapshot? Before = null,
    AppleMusicQualitySnapshot? Expected = null, AppleMusicQualityTarget? Target = null, string? JournalPath = null);

public sealed record AppleMusicQualityWorkerResponse(AppleMusicQualitySnapshot? Snapshot, string? Error = null);
