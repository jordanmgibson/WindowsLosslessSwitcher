using WindowsLosslessSwitcher.Models;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class AppleMusicQualityProcessingTests
{
    public static IEnumerable<object[]> ProcessingMatrix()
    {
        foreach (var soundCheck in Enum.GetValues<AppleMusicProcessingToggle>())
        foreach (var enhancer in Enum.GetValues<AppleMusicProcessingToggle>())
        foreach (var crossfade in Enum.GetValues<AppleMusicProcessingToggle>())
        foreach (var atmos in Enum.GetValues<AppleMusicAtmosPreference>())
            yield return [soundCheck, enhancer, crossfade, atmos];
    }

    [Theory]
    [MemberData(nameof(ProcessingMatrix))]
    public void PreferenceReportsNeverImplyTrackProcessingOrPcmProof(AppleMusicProcessingToggle soundCheck,
        AppleMusicProcessingToggle enhancer, AppleMusicProcessingToggle crossfade, AppleMusicAtmosPreference atmos)
    {
        var report = new AppleMusicProcessingPreferences(soundCheck, enhancer, crossfade, atmos);
        var values = new[] { soundCheck, enhancer, crossfade };
        var enabled = values.Contains(AppleMusicProcessingToggle.On) || atmos is AppleMusicAtmosPreference.Automatic or AppleMusicAtmosPreference.AlwaysOn;
        var complete = !values.Contains(AppleMusicProcessingToggle.Unknown) && atmos != AppleMusicAtmosPreference.Unknown;
        Assert.Equal(enabled, report.EnabledPreferenceObserved);
        Assert.Equal(complete, report.Complete);
        Assert.Equal(enabled || !complete, report.CouldChangePcm);
        Assert.False(report.PcmPreservationVerified);
        Assert.False(report.BitPerfectVerified);
        Assert.Equal(enabled ? "Processing preference enabled" : complete ? "Listed processing off (unverified)" : "Processing preferences unknown", report.DisplayLabel);
    }
}
