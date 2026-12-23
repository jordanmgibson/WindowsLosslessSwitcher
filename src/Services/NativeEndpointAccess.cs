using System.Buffers.Binary;
using System.Diagnostics;
using System.Numerics;
using NAudio.CoreAudioApi;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>The complete original headers must be included in the durable pre-write journal.</summary>
internal sealed record NativeEndpointCapture(
    string EndpointId, NativeBoundaryFormats Formats, string DeviceFormatBase64, string MixFormatBase64);

/// <summary>
/// Synchronous endpoint primitives; never probe, wait, mute, or manipulate transport.
/// PCM depth means valid precision; IEEE float32 depth means 24-bit significand precision,
/// never its 32-bit container width. The exact raw encoding and container are preserved.
/// The host owns identity/route/deadline revalidation, serialization and durable journaling.
/// </summary>
internal static class NativeEndpointAccess
{
    private static readonly Guid PcmSubFormat = new("00000001-0000-0010-8000-00AA00389B71");
    private static readonly Guid FloatSubFormat = new("00000003-0000-0010-8000-00AA00389B71");

    internal static bool IsCurrentProcessIdentity(uint agentPid, ulong agentCreated)
    {
        if (agentPid == 0 || agentPid > int.MaxValue || agentCreated == 0) return false;
        try
        {
            using var process = Process.GetProcessById((int)agentPid);
            return !process.HasExited && process.Id == agentPid &&
                unchecked((ulong)process.StartTime.ToFileTimeUtc()) == agentCreated && !process.HasExited;
        }
        catch { return false; }
    }

    /// <summary>
    /// A route is known only when every active render endpoint/session was read successfully,
    /// exactly one endpoint contains this PID, and its creation identity remains live.
    /// Inactive sessions count; names, meters and orphaned sessions never establish ownership.
    /// </summary>
    internal static string? FindUniqueRenderEndpoint(uint agentPid, ulong agentCreated)
    {
        if (!IsCurrentProcessIdentity(agentPid, agentCreated)) return null;
        try
        {
            using var enumerator = new MMDeviceEnumerator();
            var matches = new HashSet<string>(StringComparer.Ordinal);
            var endpoints = enumerator.EnumerateAudioEndPoints(DataFlow.Render, DeviceState.Active);
            foreach (var device in endpoints)
            {
                using (device)
                {
                    var manager = device.AudioSessionManager;
                    manager.RefreshSessions();
                    var sessions = manager.Sessions ?? throw new InvalidOperationException("Session enumeration is unavailable.");
                    for (var i = 0; i < sessions.Count; i++)
                    {
                        using var session = sessions[i];
                        if (session.GetProcessID == agentPid) matches.Add(device.ID);
                    }
                }
            }
            return matches.Count == 1 && IsCurrentProcessIdentity(agentPid, agentCreated) ? matches.Single() : null;
        }
        catch { return null; }
    }

    internal static NativeEndpointCapture Capture(string endpointId)
    {
        using var enumerator = new MMDeviceEnumerator();
        using var device = enumerator.GetDevice(endpointId);
        if (device.State != DeviceState.Active) throw new InvalidOperationException("Endpoint is not active.");
        var deviceBytes = PolicyConfigInterop.GetDeviceFormatBytes(endpointId);
        var mixBytes = EndpointFormatSupport.SerializeWaveFormat(device.AudioClient.MixFormat);
        return CaptureHeaders(endpointId, deviceBytes, mixBytes);
    }

    // Pure entry point for header validation and journal serialization tests.
    internal static NativeEndpointCapture CaptureHeaders(string endpointId, byte[] deviceBytes, byte[] mixBytes) =>
        new(endpointId, new(ParseNativeFormat(deviceBytes), ParseNativeFormat(mixBytes)),
            Convert.ToBase64String(deviceBytes), Convert.ToBase64String(mixBytes));

    internal static NativeBoundaryFormats Read(string endpointId) => Capture(endpointId).Formats;

    /// <summary>Readback must also prove the encoding/container omitted from the public model.</summary>
    internal static NativeBoundaryFormats Read(string endpointId, NativeEndpointCapture original)
    {
        ValidateCapture(original);
        if (!string.Equals(endpointId, original.EndpointId, StringComparison.Ordinal))
            throw new InvalidOperationException("Readback endpoint differs from the captured endpoint.");
        var actual = Capture(endpointId);
        if (!SameEncodingAndContainer(Convert.FromBase64String(original.DeviceFormatBase64),
                Convert.FromBase64String(actual.DeviceFormatBase64)) ||
            actual.MixFormatBase64 != Convert.ToBase64String(WithSampleRate(
                Convert.FromBase64String(original.MixFormatBase64), actual.Formats.Mix.RateHz)))
            throw new InvalidOperationException("Readback changed original device encoding/container or mix header fields.");
        return actual.Formats;
    }

    internal static IReadOnlyList<NativeBoundaryFormat> GetSupportedFormats(
        NativeEndpointCapture original, IReadOnlyList<EndpointFormatDescriptor> descriptors)
    {
        ValidateCapture(original);
        var result = new List<NativeBoundaryFormat>();
        foreach (var descriptor in descriptors)
        {
            if (descriptor.Origin != EndpointFormatOrigin.ExclusiveProbe) continue;
            try
            {
                var bytes = EndpointFormatSupport.SerializeWaveFormat(descriptor.NativeFormat);
                var format = ParseNativeFormat(bytes);
                if (PreservesLayout(original, format) && format.Depth == original.Formats.Device.Depth &&
                    SameEncodingAndContainer(Convert.FromBase64String(original.DeviceFormatBase64), bytes)) result.Add(format);
            }
            catch (NotSupportedException) { }
            catch (ArgumentException) { }
        }
        return result.Distinct().ToArray();
    }

    internal static void Apply(string endpointId, NativeEndpointCapture original,
        NativeBoundaryFormat target, IReadOnlyList<EndpointFormatDescriptor> descriptors)
        => Apply(endpointId, PrepareTarget(original, target, descriptors));

    /// <summary>Resolve the exact pre-probed payload before mutation so partial writes remain identifiable.</summary>
    internal static NativeEndpointCapture PrepareTarget(NativeEndpointCapture original,
        NativeBoundaryFormat target, IReadOnlyList<EndpointFormatDescriptor> descriptors)
    {
        ValidateCapture(original);
        if (!PreservesLayout(original, target) ||
            target.Depth != original.Formats.Device.Depth)
            throw new InvalidOperationException("Target changes the captured endpoint, layout or device precision.");

        // Select only an exact cached descriptor. No legacy container-depth fallback.
        foreach (var descriptor in descriptors)
        {
            if (descriptor.Origin != EndpointFormatOrigin.ExclusiveProbe) continue;
            byte[] bytes;
            try
            {
                bytes = EndpointFormatSupport.SerializeWaveFormat(descriptor.NativeFormat);
                if (ParseNativeFormat(bytes) != target ||
                    !SameEncodingAndContainer(Convert.FromBase64String(original.DeviceFormatBase64), bytes)) continue;
            }
            catch (NotSupportedException) { continue; }
            catch (ArgumentException) { continue; }
            return CaptureHeaders(original.EndpointId, bytes,
                WithSampleRate(Convert.FromBase64String(original.MixFormatBase64), target.RateHz));
        }
        throw new NotSupportedException("No exact pre-probed target preserving device encoding and container is cached.");
    }

    internal static void Apply(string endpointId, NativeEndpointCapture target)
    {
        ValidateCapture(target);
        if (!string.Equals(endpointId, target.EndpointId, StringComparison.Ordinal))
            throw new InvalidOperationException("Target endpoint differs from the captured endpoint.");
        PolicyConfigInterop.SetDeviceFormat(endpointId, Convert.FromBase64String(target.DeviceFormatBase64),
            Convert.FromBase64String(target.MixFormatBase64));
    }

    /// <summary>
    /// A failed two-format write may leave either component original or attempted. Compare exact
    /// raw payloads independently; public precision alone cannot establish rollback ownership.
    /// </summary>
    internal static bool CanRestore(NativeEndpointCapture original, NativeEndpointCapture current,
        NativeEndpointCapture attempted)
    {
        try
        {
            ValidateCapture(original);
            ValidateCapture(current);
            ValidateCapture(attempted);
            return string.Equals(original.EndpointId, current.EndpointId, StringComparison.Ordinal) &&
                string.Equals(original.EndpointId, attempted.EndpointId, StringComparison.Ordinal) &&
                (current.DeviceFormatBase64 == original.DeviceFormatBase64 || current.DeviceFormatBase64 == attempted.DeviceFormatBase64) &&
                (current.MixFormatBase64 == original.MixFormatBase64 || current.MixFormatBase64 == attempted.MixFormatBase64);
        }
        catch (Exception ex) when (ex is ArgumentException or FormatException or NotSupportedException)
        { return false; }
    }

    internal static bool Restore(string endpointId, NativeEndpointCapture original)
    {
        try
        {
            ValidateCapture(original);
            if (!string.Equals(endpointId, original.EndpointId, StringComparison.Ordinal)) return false;
            PolicyConfigInterop.SetDeviceFormat(endpointId, Convert.FromBase64String(original.DeviceFormatBase64),
                Convert.FromBase64String(original.MixFormatBase64));
            var restored = Capture(endpointId);
            return restored.DeviceFormatBase64 == original.DeviceFormatBase64 &&
                restored.MixFormatBase64 == original.MixFormatBase64 && restored.Formats == original.Formats;
        }
        catch { return false; }
    }

    private static void ValidateCapture(NativeEndpointCapture capture)
    {
        if (ParseNativeFormat(Convert.FromBase64String(capture.DeviceFormatBase64)) != capture.Formats.Device ||
            ParseNativeFormat(Convert.FromBase64String(capture.MixFormatBase64)) != capture.Formats.Mix)
            throw new ArgumentException("Journal headers do not match the recorded original formats.");
    }

    private static bool PreservesLayout(NativeEndpointCapture capture, NativeBoundaryFormat target) =>
        target.Channels == capture.Formats.Device.Channels && target.Channels == capture.Formats.Mix.Channels &&
        target.ChannelMask == capture.Formats.Device.ChannelMask && target.ChannelMask == capture.Formats.Mix.ChannelMask;

    /// <summary>Read native header fields directly; never infer valid bits from a probe candidate.</summary>
    internal static NativeBoundaryFormat ParseNativeFormat(byte[] bytes)
    {
        ArgumentNullException.ThrowIfNull(bytes);
        if (bytes.Length < 18) throw new ArgumentException("Truncated WAVEFORMATEX header.");
        var header = bytes.AsSpan();
        var extra = BinaryPrimitives.ReadUInt16LittleEndian(header[16..]);
        if (bytes.Length != 18 + extra) throw new ArgumentException("Invalid WAVEFORMATEX extension length.");
        var tag = BinaryPrimitives.ReadUInt16LittleEndian(header);
        var channels = BinaryPrimitives.ReadUInt16LittleEndian(header[2..]);
        var rate = BinaryPrimitives.ReadUInt32LittleEndian(header[4..]);
        var averageBytes = BinaryPrimitives.ReadUInt32LittleEndian(header[8..]);
        var blockAlign = BinaryPrimitives.ReadUInt16LittleEndian(header[12..]);
        var containerBits = BinaryPrimitives.ReadUInt16LittleEndian(header[14..]);
        if (channels == 0 || rate == 0 || rate > int.MaxValue || containerBits is not (16 or 24 or 32) ||
            blockAlign != channels * containerBits / 8 || (ulong)averageBytes != (ulong)rate * blockAlign)
            throw new NotSupportedException("Unknown or inconsistent PCM sample dimensions.");

        int validBits;
        uint mask;
        if (tag is 1 or 3 && extra == 0)
        {
            // WAVEFORMATEX PCM defines mono/stereo ordering; multichannel layout is unknown.
            mask = channels switch { 1 => 0x4u, 2 => 0x3u, _ => throw new NotSupportedException("PCM channel layout is unspecified.") };
            if (tag == 3 && containerBits != 32) throw new NotSupportedException("Only IEEE float32 is supported.");
            validBits = tag == 3 ? 24 : containerBits;
        }
        else if (tag == 0xfffe && extra == 22)
        {
            var subFormat = new Guid(header.Slice(24, 16));
            if (subFormat != PcmSubFormat && subFormat != FloatSubFormat)
                throw new NotSupportedException("Unknown extensible sample encoding.");
            validBits = BinaryPrimitives.ReadUInt16LittleEndian(header[18..]);
            if (subFormat == FloatSubFormat)
            {
                if (containerBits != 32 || validBits != 32)
                    throw new NotSupportedException("Only unambiguous IEEE float32 is supported.");
                validBits = 24; // IEEE 754 binary32 has 24 bits of significand precision.
            }
            mask = BinaryPrimitives.ReadUInt32LittleEndian(header[20..]);
            if (mask == 0 || BitOperations.PopCount(mask) != channels || (mask & ~0x3ffffu) != 0)
                throw new NotSupportedException("PCM speaker channel mask is unknown or inconsistent.");
        }
        else throw new NotSupportedException("Unknown PCM encoding or extension.");

        if (validBits is not (16 or 24 or 32) || validBits > containerBits)
            throw new NotSupportedException("PCM valid precision is unknown or unsupported.");
        return new NativeBoundaryFormat((int)rate, validBits, channels, mask);
    }

    private static bool SameEncodingAndContainer(byte[] original, byte[] target) =>
        original.AsSpan(0, 2).SequenceEqual(target.AsSpan(0, 2)) &&
        original.AsSpan(14, 4).SequenceEqual(target.AsSpan(14, 4)) &&
        (BinaryPrimitives.ReadUInt16LittleEndian(original) != 0xfffe ||
            original.AsSpan(18, 22).SequenceEqual(target.AsSpan(18, 22)));

    internal static byte[] WithSampleRate(byte[] original, int rateHz)
    {
        ParseNativeFormat(original);
        if (rateHz <= 0) throw new ArgumentOutOfRangeException(nameof(rateHz));
        var bytes = (byte[])original.Clone();
        var align = BinaryPrimitives.ReadUInt16LittleEndian(bytes.AsSpan(12));
        BinaryPrimitives.WriteUInt32LittleEndian(bytes.AsSpan(4), checked((uint)rateHz));
        BinaryPrimitives.WriteUInt32LittleEndian(bytes.AsSpan(8), checked((uint)rateHz * align));
        ParseNativeFormat(bytes);
        return bytes;
    }
}
