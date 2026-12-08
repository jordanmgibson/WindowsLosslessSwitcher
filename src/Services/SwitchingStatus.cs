using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

public sealed record SwitchingStatus(
    string ResolverStatusText,
    string? ActiveDeviceName,
    TrackSnapshot? Track,
    ResolvedAudioFormat? RequestedFormat,
    AudioFormatCandidate? AppliedFormat,
    string? FailureReason,
    bool WasFormatChanged = false)
{
    /// <summary>Actual queue observation, independent of recording/catalog attribution.</summary>
    public int? NativeQueueRateHz { get; init; }
    public int? NativeQueueDepth { get; init; }
    public bool NativeQueueConverted { get; init; }
}
