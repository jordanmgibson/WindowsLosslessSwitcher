namespace WindowsLosslessSwitcher.Models;

/// <summary>Protocol 13 identity is scoped to a single broker launch and agent process lifetime.
/// SourceDepthVerified may be set only by a trusted native evidence producer, never copied from
/// an untrusted protocol field. HoldId is the native high-resolution hold stamp when available.</summary>
public sealed record NativeBoundaryEvent(
    int ProtocolVersion, ulong SessionNonce, uint AgentPid, ulong AgentCreated,
    ulong Epoch, int SourceRateHz, ulong HeldSinceTickMs,
    int? SourceDepth = null, bool SourceDepthVerified = false, ulong HoldId = 0);

public sealed record NativeBoundaryRoute(string EndpointId, ulong Generation);
public sealed record NativeBoundaryExpectation(
    ulong SessionNonce, uint AgentPid, ulong AgentCreated, NativeBoundaryRoute Route);

/// <summary>Depth is valid PCM precision, not evidence of bit-perfect delivery.</summary>
public sealed record NativeBoundaryFormat(int RateHz, int Depth, int Channels, uint ChannelMask);
public sealed record NativeBoundaryFormats(NativeBoundaryFormat Device, NativeBoundaryFormat Mix);

/// <summary>Only pre-probed formats from the exact route generation belong in this snapshot.</summary>
public sealed record NativeBoundarySnapshot(
    NativeBoundaryRoute Route, NativeBoundaryFormats Current,
    IReadOnlyCollection<NativeBoundaryFormat> SupportedFormats,
    IReadOnlyCollection<int> AllowedRates, IReadOnlyCollection<int> AllowedDepths);

/// <summary>Persist this record before either format setter runs; restore each original format.
/// Target is the device format; expected mix is Original.Mix with only its RateHz changed.</summary>
public sealed record NativeBoundaryJournal(
    NativeBoundaryEvent Boundary, NativeBoundaryExpectation Expected,
    NativeBoundaryFormats Original, NativeBoundaryFormat Target);

public enum NativeBoundaryStatus
{
    Verified, Unchanged, Rejected, WriterBusy, Cancelled, Failed, RollbackFailed, ReleaseFailed
}

public sealed record NativeBoundaryResult(
    NativeBoundaryStatus Status, bool VerifiedOutput, bool Unchanged, bool Converted,
    bool SourceDepthKnown, NativeBoundaryFormat? Output, double ElapsedMs, string Note);
