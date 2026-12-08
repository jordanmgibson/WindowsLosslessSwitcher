using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Abstractions;

/// <summary>
/// Bounded, synchronous boundary primitives. Implementations must use cached capabilities;
/// never probe hardware, pause/mute/restart transport, or wait for arbitrary renderer recovery.
/// Every primitive must return promptly within the hold budget. Do not detach native writes
/// onto tasks: a timeout cannot safely abandon a format setter that may still mutate output.
/// </summary>
public interface INativeBoundaryBackend
{
    NativeBoundarySnapshot CaptureSnapshot(NativeBoundaryExpectation expected);

    /// <summary>Check live session/process creation identity, exact route generation, held epoch,
    /// full hold stamp (HoldId plus epoch), and remaining hold deadline. Called again immediately before mutation.</summary>
    bool Revalidate(NativeBoundaryEvent boundary, NativeBoundaryExpectation expected);

    /// <summary>Durably record original device AND mix formats before any mutation; throw on failure.</summary>
    void WriteJournal(NativeBoundaryJournal journal);
    /// <summary>Target describes the device format. Change only the mix rate to target.RateHz;
    /// preserve its existing precision, container encoding, channels, and channel mask.</summary>
    void ApplyBothFormats(NativeBoundaryExpectation expected, NativeBoundaryFormat target);
    NativeBoundaryFormats ReadBothFormats(NativeBoundaryExpectation expected);

    /// <summary>Restore both originals, guarding against writing to a replaced endpoint/process.
    /// Return only once both readbacks match their originals; false means recovery is unverified.</summary>
    bool RestoreBothFormats(NativeBoundaryJournal journal);

    /// <summary>Release only the exact session/process/epoch/hold stamp in the event, even on rejection.
    /// Idempotent and bounded; must not release a newer hold of the same queue.
    /// outputVerified is authorized only by the kernel's final checks, never by an
    /// intermediate successful read.</summary>
    void ReleaseHeldEpoch(NativeBoundaryEvent boundary, bool outputVerified);
}
