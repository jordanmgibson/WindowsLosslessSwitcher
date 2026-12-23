using System.Buffers.Binary;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class NativeEndpointAccessTests
{
    private static readonly Guid Pcm = new("00000001-0000-0010-8000-00AA00389B71");
    private static readonly Guid Float = new("00000003-0000-0010-8000-00AA00389B71");

    [Fact]
    public void CaptureHeaders_PreservesDifferentDeviceAndMixPayloadsExactly()
    {
        var device = Header(44100, 32, 24);
        var mix = Header(48000, 32, 32, Float);
        var capture = NativeEndpointAccess.CaptureHeaders("endpoint", device, mix);

        Assert.Equal("endpoint", capture.EndpointId);
        Assert.Equal(new NativeBoundaryFormats(new(44100, 24, 2, 3), new(48000, 24, 2, 3)), capture.Formats);
        Assert.Equal(device, Convert.FromBase64String(capture.DeviceFormatBase64));
        Assert.Equal(mix, Convert.FromBase64String(capture.MixFormatBase64));
        device[0] = 0;
        mix[0] = 0;
        Assert.Equal(0xfe, Convert.FromBase64String(capture.DeviceFormatBase64)[0]);
        Assert.Equal(0xfe, Convert.FromBase64String(capture.MixFormatBase64)[0]);
    }

    [Theory]
    [InlineData(16, 16)]
    [InlineData(24, 24)]
    [InlineData(32, 24)]
    [InlineData(32, 32)]
    public void ParseNativeFormat_IntegerPrecisionComesFromValidBits(int containerBits, int validBits)
    {
        Assert.Equal(new NativeBoundaryFormat(48000, validBits, 2, 3),
            NativeEndpointAccess.ParseNativeFormat(Header(48000, containerBits, validBits)));
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public void ParseNativeFormat_Float32Has24BitsOfPrecision(bool extensible)
    {
        var header = extensible ? Header(48000, 32, 32, Float) : BasicHeader(48000, 32, 3);
        Assert.Equal(new NativeBoundaryFormat(48000, 24, 2, 3), NativeEndpointAccess.ParseNativeFormat(header));
    }

    [Theory]
    [InlineData("zero-mask")]
    [InlineData("mask-channel-count")]
    [InlineData("unknown-speaker")]
    [InlineData("zero-valid-bits")]
    [InlineData("precision-exceeds-container")]
    [InlineData("float64")]
    [InlineData("ambiguous-float-valid-bits")]
    [InlineData("unknown-subformat")]
    [InlineData("unknown-tag")]
    [InlineData("zero-rate")]
    [InlineData("zero-channels")]
    [InlineData("bad-align")]
    [InlineData("bad-average")]
    public void ParseNativeFormat_RefusesUnprovenOrInconsistentHeaders(string defect)
    {
        var header = Header(48000, 32, 24);
        switch (defect)
        {
            case "zero-mask": Write32(header, 20, 0); break;
            case "mask-channel-count": Write32(header, 20, 4); break;
            case "unknown-speaker": Write32(header, 20, 0x80000001); break;
            case "zero-valid-bits": Write16(header, 18, 0); break;
            case "precision-exceeds-container": header = Header(48000, 16, 24); break;
            case "float64": header = Header(48000, 64, 64, Float); break;
            case "ambiguous-float-valid-bits": header = Header(48000, 32, 24, Float); break;
            case "unknown-subformat": Guid.Empty.TryWriteBytes(header.AsSpan(24)); break;
            case "unknown-tag": Write16(header, 0, 6); break;
            case "zero-rate": Write32(header, 4, 0); break;
            case "zero-channels": Write16(header, 2, 0); break;
            case "bad-align": Write16(header, 12, 4); break;
            case "bad-average": Write32(header, 8, 1); break;
        }
        Assert.Throws<NotSupportedException>(() => NativeEndpointAccess.ParseNativeFormat(header));
    }

    [Theory]
    [InlineData(0)]
    [InlineData(16)]
    [InlineData(17)]
    [InlineData(18)]
    [InlineData(39)]
    [InlineData(41)]
    public void ParseNativeFormat_RejectsTruncationAndUnrecordedTrailingBytes(int length)
    {
        var header = Header(48000, 32, 24);
        Array.Resize(ref header, length);
        Assert.Throws<ArgumentException>(() => NativeEndpointAccess.ParseNativeFormat(header));
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void WithSampleRate_ChangesOnlyRateAndAverageBytesWithoutMutatingInput(bool floatingPoint)
    {
        var header = Header(44100, 32, floatingPoint ? 32 : 24, floatingPoint ? Float : Pcm);
        var original = (byte[])header.Clone();
        var changed = NativeEndpointAccess.WithSampleRate(header, 96000);

        Assert.NotSame(header, changed);
        Assert.Equal(original, header);
        Assert.Equal(96000u, BinaryPrimitives.ReadUInt32LittleEndian(changed.AsSpan(4)));
        Assert.Equal(96000u * 8, BinaryPrimitives.ReadUInt32LittleEndian(changed.AsSpan(8)));
        Assert.Equal(original[..4], changed[..4]);
        Assert.Equal(original[12..], changed[12..]);
        Assert.Equal(new NativeBoundaryFormat(96000, 24, 2, 3), NativeEndpointAccess.ParseNativeFormat(changed));
    }

    [Theory]
    [InlineData(0)]
    [InlineData(-1)]
    public void WithSampleRate_RejectsNonpositiveRate(int rate) =>
        Assert.Throws<ArgumentOutOfRangeException>(() => NativeEndpointAccess.WithSampleRate(Header(48000, 32, 24), rate));

    [Fact]
    public void WithSampleRate_RejectsAverageByteRateOverflowWithoutInputMutation()
    {
        var original = Header(48000, 32, 24);
        var before = (byte[])original.Clone();
        Assert.Throws<OverflowException>(() => NativeEndpointAccess.WithSampleRate(original, int.MaxValue));
        Assert.Equal(before, original);
    }

    [Fact]
    public void GetSupportedFormats_RequiresExactProbedEncodingContainerAndLayout()
    {
        var original = NativeEndpointAccess.CaptureHeaders("endpoint", Header(48000, 32, 24), Header(48000, 32, 32, Float));
        var exact = Descriptor(Header(96000, 32, 24));
        var descriptors = new[]
        {
            exact,
            exact with { Origin = EndpointFormatOrigin.PropertyStore },
            Descriptor(Header(96000, 24, 24)), // Same precision, different container.
            Descriptor(Header(96000, 32, 32, Float)), // Same public precision, different encoding.
            Descriptor(Header(96000, 32, 32)), // Same container, different integer precision.
            Descriptor(BasicHeader(96000, 24, 1)), // Same public precision/layout, different header shape.
            Descriptor(Header(96000, 32, 24, mask: 12)), // Same channel count, different speakers.
            exact // Duplicate probe evidence must not duplicate the public target.
        };

        Assert.Equal(new[] { new NativeBoundaryFormat(96000, 24, 2, 3) },
            NativeEndpointAccess.GetSupportedFormats(original, descriptors));
    }

    [Fact]
    public void GetSupportedFormats_RejectsCaptureWhoseJournalDoesNotMatchItsRawHeader()
    {
        var original = NativeEndpointAccess.CaptureHeaders("endpoint", Header(48000, 32, 24), Header(48000, 32, 32, Float));
        var tampered = original with { Formats = original.Formats with { Device = original.Formats.Device with { Depth = 32 } } };
        Assert.Throws<ArgumentException>(() => NativeEndpointAccess.GetSupportedFormats(tampered, Array.Empty<EndpointFormatDescriptor>()));
    }

    [Fact]
    public void PrepareTarget_PreservesExactDescriptorAndChangesOnlyMixRate()
    {
        var device = Header(44100, 32, 24);
        var mix = Header(48000, 32, 32, Float);
        var original = NativeEndpointAccess.CaptureHeaders("endpoint", device, mix);
        var descriptor = Descriptor(Header(96000, 32, 24));

        var target = NativeEndpointAccess.PrepareTarget(original, new(96000, 24, 2, 3), new[] { descriptor });

        Assert.Equal(original.EndpointId, target.EndpointId);
        Assert.Equal(EndpointFormatSupport.SerializeWaveFormat(descriptor.NativeFormat), Convert.FromBase64String(target.DeviceFormatBase64));
        Assert.Equal(NativeEndpointAccess.WithSampleRate(mix, 96000), Convert.FromBase64String(target.MixFormatBase64));
        Assert.Equal(device, Convert.FromBase64String(original.DeviceFormatBase64));
        Assert.Equal(mix, Convert.FromBase64String(original.MixFormatBase64));
    }

    [Theory]
    [InlineData("unprobed")]
    [InlineData("container")]
    [InlineData("encoding")]
    [InlineData("layout")]
    public void PrepareTarget_RefusesDescriptorSubstitution(string defect)
    {
        var original = NativeEndpointAccess.CaptureHeaders("endpoint", Header(48000, 32, 24), Header(48000, 32, 32, Float));
        var descriptor = defect switch
        {
            "unprobed" => Descriptor(Header(96000, 32, 24)) with { Origin = EndpointFormatOrigin.PropertyStore },
            "container" => Descriptor(Header(96000, 24, 24)),
            "encoding" => Descriptor(Header(96000, 32, 32, Float)),
            _ => Descriptor(Header(96000, 32, 24, mask: 12))
        };

        Assert.Throws<NotSupportedException>(() => NativeEndpointAccess.PrepareTarget(original, new(96000, 24, 2, 3), new[] { descriptor }));
    }

    [Theory]
    [InlineData(false, false)]
    [InlineData(false, true)]
    [InlineData(true, false)]
    [InlineData(true, true)]
    public void CanRestore_AllowsEachExactOriginalOrAttemptedComponent(bool deviceWasWritten, bool mixWasWritten)
    {
        var original = NativeEndpointAccess.CaptureHeaders("endpoint", Header(44100, 32, 24), Header(48000, 32, 32, Float));
        var attempted = NativeEndpointAccess.PrepareTarget(original, new(96000, 24, 2, 3), new[] { Descriptor(Header(96000, 32, 24)) });
        var current = NativeEndpointAccess.CaptureHeaders("endpoint",
            Convert.FromBase64String((deviceWasWritten ? attempted : original).DeviceFormatBase64),
            Convert.FromBase64String((mixWasWritten ? attempted : original).MixFormatBase64));

        Assert.True(NativeEndpointAccess.CanRestore(original, current, attempted));
    }

    [Theory]
    [InlineData("device-rate")]
    [InlineData("device-container")]
    [InlineData("device-encoding")]
    [InlineData("device-layout")]
    [InlineData("mix-rate")]
    [InlineData("mix-container")]
    [InlineData("mix-encoding")]
    [InlineData("mix-layout")]
    [InlineData("current-endpoint")]
    [InlineData("attempted-endpoint")]
    [InlineData("journal-metadata")]
    [InlineData("journal-base64")]
    public void CanRestore_RejectsThirdPartyHeadersOrInvalidJournal(string defect)
    {
        var original = NativeEndpointAccess.CaptureHeaders("endpoint", Header(44100, 32, 24), Header(48000, 32, 32, Float));
        var attempted = NativeEndpointAccess.PrepareTarget(original, new(96000, 24, 2, 3), new[] { Descriptor(Header(96000, 32, 24)) });
        var device = Convert.FromBase64String(attempted.DeviceFormatBase64);
        var mix = Convert.FromBase64String(attempted.MixFormatBase64);
        switch (defect)
        {
            case "device-rate": device = Header(192000, 32, 24); break;
            case "device-container": device = Header(96000, 24, 24); break;
            case "device-encoding": device = Header(96000, 32, 32, Float); break;
            case "device-layout": device = Header(96000, 32, 24, mask: 12); break;
            case "mix-rate": mix = Header(192000, 32, 32, Float); break;
            case "mix-container": mix = Header(96000, 24, 24); break;
            case "mix-encoding": mix = Header(96000, 32, 24); break;
            case "mix-layout": mix = Header(96000, 32, 32, Float, 12); break;
        }
        var current = NativeEndpointAccess.CaptureHeaders(defect == "current-endpoint" ? "other-endpoint" : "endpoint", device, mix);
        if (defect == "attempted-endpoint") attempted = attempted with { EndpointId = "other-endpoint" };
        if (defect == "journal-metadata") original = original with { Formats = original.Formats with { Device = original.Formats.Device with { Depth = 32 } } };
        if (defect == "journal-base64") original = original with { DeviceFormatBase64 = "invalid base64" };

        Assert.False(NativeEndpointAccess.CanRestore(original, current, attempted));
    }

    private static EndpointFormatDescriptor Descriptor(byte[] bytes) =>
        EndpointFormatSupport.TryParseDeviceFormat(bytes, EndpointFormatOrigin.ExclusiveProbe)
        ?? throw new InvalidOperationException("Test descriptor did not marshal.");

    private static byte[] Header(int rate, int containerBits, int validBits, Guid? encoding = null, uint mask = 3)
    {
        var header = new byte[40];
        Write16(header, 0, 0xfffe);
        Write16(header, 2, 2);
        Write32(header, 4, (uint)rate);
        Write32(header, 8, (uint)(rate * 2 * containerBits / 8));
        Write16(header, 12, 2 * containerBits / 8);
        Write16(header, 14, containerBits);
        Write16(header, 16, 22);
        Write16(header, 18, validBits);
        Write32(header, 20, mask);
        (encoding ?? Pcm).TryWriteBytes(header.AsSpan(24));
        return header;
    }

    private static byte[] BasicHeader(int rate, int containerBits, int tag)
    {
        var header = Header(rate, containerBits, containerBits)[..18];
        Write16(header, 0, tag);
        Write16(header, 16, 0);
        return header;
    }

    private static void Write16(byte[] header, int offset, int value) =>
        BinaryPrimitives.WriteUInt16LittleEndian(header.AsSpan(offset), checked((ushort)value));
    private static void Write32(byte[] header, int offset, uint value) =>
        BinaryPrimitives.WriteUInt32LittleEndian(header.AsSpan(offset), value);
}
