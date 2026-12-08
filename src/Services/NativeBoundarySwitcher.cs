using System.Diagnostics;
using WindowsLosslessSwitcher.Abstractions;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>Hardware-free transaction kernel. Caller supplies the coordinator's single writer gate.</summary>
public sealed class NativeBoundarySwitcher
{
    public const int ProtocolVersion = 13;
    public const int MaximumHoldMs = 500;
    public const int CompletionReserveMs = 50;
    public const int MaximumWriterWaitMs = 100;
    private static readonly HashSet<int> KnownRates = new() { 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000, 176400, 192000, 352800, 384000, 705600, 768000 };
    private readonly INativeBoundaryBackend _backend;
    private readonly SemaphoreSlim _writer;
    private readonly Func<ulong> _tickMs;
    private readonly object _epochGate = new();
    private readonly Dictionary<(ulong, uint, ulong), SessionHolds> _sessions = new();
    private long _nextArrival;
    private sealed class SessionHolds
    {
        public HashSet<(ulong Epoch, ulong Hold)> Seen { get; } = new();
        public long LatestArrival { get; set; }
    }

    public NativeBoundarySwitcher(INativeBoundaryBackend backend, SemaphoreSlim sharedWriter, Func<ulong>? tickMs = null)
    {
        _backend = backend ?? throw new ArgumentNullException(nameof(backend));
        _writer = sharedWriter ?? throw new ArgumentNullException(nameof(sharedWriter));
        _tickMs = tickMs ?? (() => unchecked((ulong)Environment.TickCount64));
    }

    public async Task<NativeBoundaryResult> SwitchAsync(NativeBoundaryEvent boundary,
        NativeBoundaryExpectation expected, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(boundary);
        ArgumentNullException.ThrowIfNull(expected);
        var timer = Stopwatch.StartNew();
        var depthKnown = boundary.SourceDepthVerified && boundary.SourceDepth is 16 or 24 or 32;
        NativeBoundaryResult result = Make(NativeBoundaryStatus.Rejected, "Boundary rejected.");
        NativeBoundaryJournal? journal = null;
        var acquired = false;
        var mutationAttempted = false;
        long arrival = 0;
        try
        {
            if (!ValidIdentity(boundary, expected) || !HasBudget(boundary))
                result = Make(NativeBoundaryStatus.Rejected, "Identity, source rate, or hold deadline is invalid.");
            else if (!ClaimHold(boundary, out arrival))
                result = Make(NativeBoundaryStatus.Rejected, "Exact held boundary was already processed within this broker session.");
            else
            {
                cancellationToken.ThrowIfCancellationRequested();
                var remaining = MaximumHoldMs - CompletionReserveMs - (int)(_tickMs() - boundary.HeldSinceTickMs);
                acquired = await _writer.WaitAsync(Math.Clamp(remaining, 0, MaximumWriterWaitMs), cancellationToken).ConfigureAwait(false);
                if (!acquired)
                    result = Make(NativeBoundaryStatus.WriterBusy, "Shared format writer remained busy; output unchanged.");
                else if (!CanProceed(boundary, expected, arrival, cancellationToken))
                    result = Make(NativeBoundaryStatus.Rejected, "Boundary expired or live identity, route, or held epoch changed.");
                else
                {
                    var snapshot = _backend.CaptureSnapshot(expected);
                    var target = Plan(boundary, snapshot);
                    if (snapshot.Route != expected.Route || target is null)
                        result = Make(NativeBoundaryStatus.Rejected, "No strictly supported format preserves the current channel layout and precision.");
                    else if (!CanProceed(boundary, expected, arrival, cancellationToken))
                        result = Make(NativeBoundaryStatus.Rejected, "Boundary changed while reading the current output.");
                    else if (snapshot.Current.Device == target && snapshot.Current.Mix == (snapshot.Current.Mix with { RateHz = target.RateHz }))
                    {
                        var readback = _backend.ReadBothFormats(expected);
                        result = readback.Device == target && readback.Mix == (snapshot.Current.Mix with { RateHz = target.RateHz }) && CanProceed(boundary, expected, arrival, cancellationToken)
                            ? Make(NativeBoundaryStatus.Unchanged, "Current device and mix formats verified; output unchanged.", target, true, true)
                            : Make(NativeBoundaryStatus.Rejected, "Current output could not be verified; no format write attempted.");
                    }
                    else
                    {
                        journal = new NativeBoundaryJournal(boundary, expected, snapshot.Current, target);
                        _backend.WriteJournal(journal);
                        // Journal I/O can consume time: check the live identity AND deadline immediately before writing.
                        if (!CanProceed(boundary, expected, arrival, cancellationToken))
                            result = Make(NativeBoundaryStatus.Rejected, "Boundary changed before mutation; output unchanged.");
                        else
                        {
                            mutationAttempted = true; // Even a throwing setter may have partially changed one format.
                            _backend.ApplyBothFormats(expected, target);
                            cancellationToken.ThrowIfCancellationRequested();
                            var readback = _backend.ReadBothFormats(expected);
                            if (readback.Device != target || readback.Mix != (snapshot.Current.Mix with { RateHz = target.RateHz }) || !CanProceed(boundary, expected, arrival, cancellationToken))
                                throw new InvalidOperationException("Device and mix readback or live boundary verification failed.");
                            result = Make(NativeBoundaryStatus.Verified, "Device and mix formats verified.", target, true);
                        }
                    }
                }
            }
        }
        catch (OperationCanceledException)
        {
            result = Make(NativeBoundaryStatus.Cancelled, "Boundary transaction cancelled.");
        }
        catch (Exception ex)
        {
            result = Make(NativeBoundaryStatus.Failed, $"Boundary transaction failed ({ex.GetType().Name}).");
        }
        finally
        {
            if (mutationAttempted && !result.VerifiedOutput && journal is not null)
            {
                try
                {
                    var restored = _backend.RestoreBothFormats(journal);
                    result = result with { Status = restored ? result.Status : NativeBoundaryStatus.RollbackFailed,
                        Unchanged = restored, Note = result.Note + (restored ? " Both original formats restored and verified." : " Original format restoration could not be verified.") };
                }
                catch (Exception ex)
                {
                    result = result with { Status = NativeBoundaryStatus.RollbackFailed, Note = result.Note + $" Restoration failed ({ex.GetType().Name})." };
                }
            }
            // Release while still owning the writer. Neither cancellation nor an earlier failure may skip it.
            try { _backend.ReleaseHeldEpoch(boundary, result.VerifiedOutput); }
            catch (Exception ex)
            {
                result = result with { Status = NativeBoundaryStatus.ReleaseFailed, Note = result.Note + $" Exact epoch release failed ({ex.GetType().Name})." };
            }
            finally { if (acquired) _writer.Release(); }
        }
        var depthNote = depthKnown ? "Source depth verified by native evidence." : "Source depth unknown; retained at least current precision.";
        return result with { Unchanged = result.Unchanged || !mutationAttempted, ElapsedMs = timer.Elapsed.TotalMilliseconds,
            Note = $"{result.Note} {depthNote} Elapsed {timer.Elapsed.TotalMilliseconds:0.0} ms. Output format verification does not prove bit-perfect or gapless playback." };

        NativeBoundaryResult Make(NativeBoundaryStatus status, string note, NativeBoundaryFormat? output = null,
            bool verified = false, bool unchanged = false) => new(status, verified, unchanged,
                output is not null && output.RateHz < boundary.SourceRateHz, depthKnown, output, 0,
                note + (output is not null && output.RateHz < boundary.SourceRateHz ? " Lower-rate output is explicitly converted." : ""));
    }

    private bool CanProceed(NativeBoundaryEvent boundary, NativeBoundaryExpectation expected, long arrival, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        return HasBudget(boundary) && IsLatest(boundary, arrival) && _backend.Revalidate(boundary, expected) && HasBudget(boundary) && IsLatest(boundary, arrival);
    }

    private bool HasBudget(NativeBoundaryEvent boundary)
    {
        var now = _tickMs();
        return now >= boundary.HeldSinceTickMs && now - boundary.HeldSinceTickMs <= MaximumHoldMs - CompletionReserveMs;
    }

    private static bool ValidIdentity(NativeBoundaryEvent b, NativeBoundaryExpectation e) =>
        b.ProtocolVersion == ProtocolVersion && b.SessionNonce != 0 && b.AgentPid != 0 && b.AgentCreated != 0 && b.Epoch != 0 &&
        b.SessionNonce == e.SessionNonce && b.AgentPid == e.AgentPid && b.AgentCreated == e.AgentCreated &&
        e.Route is not null && !string.IsNullOrWhiteSpace(e.Route.EndpointId) && e.Route.Generation != 0 && KnownRates.Contains(b.SourceRateHz) &&
        (!b.SourceDepthVerified || b.SourceDepth is 16 or 24 or 32);

    private bool ClaimHold(NativeBoundaryEvent b, out long arrival)
    {
        lock (_epochGate)
        {
            var key = (b.SessionNonce, b.AgentPid, b.AgentCreated);
            if (!_sessions.TryGetValue(key, out var session)) _sessions[key] = session = new SessionHolds();
            // Queue epochs name queue creation, not playback order. A queue may start again;
            // the monotonic arrival generation supersedes work while exact hold identity deduplicates it.
            if (!session.Seen.Add((b.Epoch, b.HoldId == 0 ? b.HeldSinceTickMs : b.HoldId)))
            {
                arrival = 0;
                return false;
            }
            arrival = ++_nextArrival;
            session.LatestArrival = arrival;
            return true;
        }
    }

    private bool IsLatest(NativeBoundaryEvent b, long arrival)
    {
        lock (_epochGate) return _sessions.TryGetValue((b.SessionNonce, b.AgentPid, b.AgentCreated), out var session) && session.LatestArrival == arrival;
    }
    /// <summary>Pure planning: exact source rate first, then supported integer divisors. Empty allowlists deny all.</summary>
    public static NativeBoundaryFormat? Plan(NativeBoundaryEvent boundary, NativeBoundarySnapshot snapshot)
    {
        var device = snapshot.Current.Device;
        var mix = snapshot.Current.Mix;
        if (!KnownRates.Contains(boundary.SourceRateHz) || device.Channels <= 0 || device.Channels != mix.Channels ||
            device.ChannelMask != mix.ChannelMask || device.Depth <= 0 || mix.Depth <= 0) return null;
        var sourceDepth = boundary.SourceDepthVerified && boundary.SourceDepth is 16 or 24 or 32 ? boundary.SourceDepth.Value : 0;
        if (sourceDepth > mix.Depth) return null;
        var minimumDepth = Math.Max(device.Depth, sourceDepth);
        return snapshot.SupportedFormats.Where(f => f.RateHz > 0 && KnownRates.Contains(f.RateHz) && f.RateHz <= boundary.SourceRateHz &&
                boundary.SourceRateHz % f.RateHz == 0 && snapshot.AllowedRates.Contains(f.RateHz) &&
                f.Depth >= minimumDepth && snapshot.AllowedDepths.Contains(f.Depth) && f.Channels == device.Channels && f.ChannelMask == device.ChannelMask)
            .OrderByDescending(f => f.RateHz).ThenBy(f => f.Depth).FirstOrDefault();
    }
}
