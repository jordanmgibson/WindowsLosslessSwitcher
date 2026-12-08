using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>Pure planning. Never changes Apple settings, starts downloads or removes existing assets.</summary>
public static class DownloadUpgradePlanner
{
    public static readonly TimeSpan EvidenceLifetime = TimeSpan.FromSeconds(30);

    public static DownloadPlanningResult Plan(DownloadPlanningRequest request, DateTimeOffset now)
    {
        if (request is null || request.Identity is null || !request.Identity.IsValid ||
            request.Evidence is null || request.Candidates is null || request.Candidates.Count > 1024 ||
            !Enum.IsDefined(request.Ceiling)) return Block(DownloadPlanningDecision.InvalidInput);
        var evidence = request.Evidence;
        if (evidence.Identity is null || !evidence.Identity.IsValid || !Enum.IsDefined(evidence.Session) ||
            !Enum.IsDefined(evidence.Network)) return Block(DownloadPlanningDecision.InvalidInput);
        if (!evidence.IdentityVerified) return Block(DownloadPlanningDecision.IdentityUnverified);
        if (evidence.Identity != request.Identity) return Block(DownloadPlanningDecision.IdentityChanged);
        if (evidence.ObservedAt > now || now - evidence.ObservedAt > EvidenceLifetime)
            return Block(DownloadPlanningDecision.StaleEvidence);
        if (evidence.Session == DownloadPlanningSession.Unknown) return Block(DownloadPlanningDecision.SessionUnknown);
        if (evidence.Session == DownloadPlanningSession.ReauthenticationRequired)
            return Block(DownloadPlanningDecision.ReauthenticationRequired);
        if (!evidence.AccountBoundCloudAccessVerified) return Block(DownloadPlanningDecision.CloudAccessUnverified);
        if (evidence.Network == DownloadPlanningNetwork.Unknown) return Block(DownloadPlanningDecision.NetworkUnknown);
        if (evidence.Network is DownloadPlanningNetwork.Other or DownloadPlanningNetwork.Offline)
            return Block(DownloadPlanningDecision.WifiRequired);
        if (evidence.Network == DownloadPlanningNetwork.WifiMetered && (!request.AllowMeteredWifi || request.RequireUnmeteredWifi))
            return Block(DownloadPlanningDecision.UnmeteredWifiRequired);
        if (evidence.CurrentlyPlaying is null) return Block(DownloadPlanningDecision.PlaybackUnknown);
        if (evidence.CurrentlyPlaying == true) return Block(DownloadPlanningDecision.CurrentlyPlaying);
        if (evidence.Downloaded is null) return Block(DownloadPlanningDecision.LocalStateUnknown);
        if (evidence.Downloaded == true && evidence.LocalQuality?.IsValid != true)
            return Block(DownloadPlanningDecision.LocalQualityUnknown);
        if (evidence.Downloaded == false && evidence.LocalQuality is not null)
            return Block(DownloadPlanningDecision.InvalidInput);

        // A quality ceiling never supplies a candidate's encoding resolution. Only a verified
        // stereo variant of this exact binding may enter the dominance comparison.
        var variants = request.Candidates.Where(c => c is not null && c.Identity == request.Identity &&
                c.StereoVariantVerified && c.Quality is not null && c.Quality.PermittedBy(request.Ceiling))
            .Select(c => c.Quality).Distinct().ToArray();
        if (variants.Length == 0) return Block(DownloadPlanningDecision.NoVerifiedVariant);
        var improvements = variants.Where(q => evidence.LocalQuality is null || q.Improves(evidence.LocalQuality)).ToArray();
        if (improvements.Length == 0) return Block(DownloadPlanningDecision.NoImprovement);
        var best = improvements.Where(q => !improvements.Any(other => other.Improves(q))).ToArray();
        if (best.Length != 1) return Block(DownloadPlanningDecision.ChoiceRequired);
        return new(DownloadPlanningDecision.ReadyForIntent, best[0],
            "Ready to save a local download intent. Apple download execution and replacement are unavailable.");
    }

    private static DownloadPlanningResult Block(DownloadPlanningDecision reason) => new(reason, null, reason switch
    {
        DownloadPlanningDecision.IdentityUnverified => "A fresh account and recording binding is required.",
        DownloadPlanningDecision.IdentityChanged => "The observed account or recording differs from the requested song.",
        DownloadPlanningDecision.StaleEvidence => "The evidence is expired or future-dated. Collect a fresh observation.",
        DownloadPlanningDecision.SessionUnknown => "Sign-in session evidence is unavailable.",
        DownloadPlanningDecision.ReauthenticationRequired => "Apple Music requires sign-in.",
        DownloadPlanningDecision.CloudAccessUnverified => "Fresh account-bound cloud-access evidence is unavailable.",
        DownloadPlanningDecision.NetworkUnknown => "Network eligibility is unknown.",
        DownloadPlanningDecision.WifiRequired => "Wi-Fi is required.",
        DownloadPlanningDecision.UnmeteredWifiRequired => "Unmetered Wi-Fi is required by the current policy.",
        DownloadPlanningDecision.CurrentlyPlaying => "The currently playing song is left unchanged.",
        DownloadPlanningDecision.PlaybackUnknown => "Playback state is unknown.",
        DownloadPlanningDecision.LocalStateUnknown => "The local download state is unknown.",
        DownloadPlanningDecision.LocalQualityUnknown => "The existing download's encoding has not been verified.",
        DownloadPlanningDecision.NoVerifiedVariant => "No verified stereo variant satisfies this quality ceiling.",
        DownloadPlanningDecision.NoImprovement => "No verified variant improves the existing encoding in both dimensions.",
        DownloadPlanningDecision.ChoiceRequired => "Available variants trade sample rate against bit depth; a choice is required.",
        _ => "Download planning inputs are invalid.",
    });
}
