using System.ComponentModel;
using System.Windows;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;

namespace WindowsLosslessSwitcher.Views;

public partial class AppleMusicQualityWindow : Window
{
    private readonly AppleMusicQualityControls _quality = new();
    private AppleMusicQualityPreview? _preview;
    private bool _busy;
    public AppleMusicQualityWindow()
    {
        InitializeComponent();
        var choices = new[] { new QualityChoice(AppleMusicQualityTier.HighQuality, "High Quality (AAC 256 kbps)"),
            new QualityChoice(AppleMusicQualityTier.Lossless, "Lossless (up to 24-bit/48 kHz)"),
            new QualityChoice(AppleMusicQualityTier.HiResLossless, "Hi-Res Lossless (up to 24-bit/192 kHz)") };
        StreamingChoice.ItemsSource = choices;
        DownloadChoice.ItemsSource = choices;
        StreamingChoice.DisplayMemberPath = DownloadChoice.DisplayMemberPath = nameof(QualityChoice.Label);
        StreamingChoice.SelectedValuePath = DownloadChoice.SelectedValuePath = nameof(QualityChoice.Tier);
        StreamingChoice.SelectedValue = DownloadChoice.SelectedValue = AppleMusicQualityTier.HiResLossless;
        if (_quality.HasRecoveryJournal) StateText.Text = "A previous change is recorded. Keep the verified settings or restore the originals before making another change.";
        Closing += OnClosing;
    }
    private sealed record QualityChoice(AppleMusicQualityTier Tier, string Label)
    {
        public override string ToString() => Label;
    }
    private void OnClosing(object? sender, CancelEventArgs e)
    {
        // The worker must settle or be terminated before its operation ownership is lost.
        if (_busy) { e.Cancel = true; StateText.Text = "Waiting for the bounded Apple Music preference operation to finish."; }
    }
    private async Task Run(Func<Task> action)
    {
        if (_busy) return;
        _busy = true; ApplyButton.IsEnabled = false;
        try { await action(); }
        catch (Exception ex) { StateText.Text = ex.Message; _preview = null; }
        finally { _busy = false; ApplyButton.IsEnabled = _preview?.ChangesSettings == true; }
    }
    private void RenderSnapshot(AppleMusicQualitySnapshot s)
    {
        StateText.Text = $"Streaming: {s.Streaming}\nDownload: {s.Download}\nLossless audio: {(s.LosslessEnabled ? "On" : "Off")}";
        ProcessingText.Text = $"{s.Processing.DisplayLabel}\nSound Check: {s.Processing.SoundCheck}; Sound Enhancer: {s.Processing.SoundEnhancer}; crossfade: {s.Processing.Crossfade}; Dolby Atmos: {s.Processing.DolbyAtmos}.\nPreferences alone do not verify bit-perfect playback.";
    }
    private async void ReadPreferences(object sender, RoutedEventArgs e) => await Run(async () => { _preview = null; RenderSnapshot(await _quality.InspectAsync()); });
    private async void PreviewStreaming(object sender, RoutedEventArgs e) => await Preview(AppleMusicQualityTarget.Streaming, (AppleMusicQualityTier)StreamingChoice.SelectedValue);
    private async void PreviewDownload(object sender, RoutedEventArgs e) => await Preview(AppleMusicQualityTarget.Download, (AppleMusicQualityTier)DownloadChoice.SelectedValue);
    private Task Preview(AppleMusicQualityTarget target, AppleMusicQualityTier tier) => Run(async () =>
    {
        _preview = await _quality.PreviewAsync(target, tier);
        RenderSnapshot(_preview.Before);
        PreviewText.Text = $"Preview — streaming: {_preview.Before.Streaming} → {_preview.Expected.Streaming}; download: {_preview.Before.Download} → {_preview.Expected.Download}. Apply changes only the selected preference. New downloads follow the chosen ceiling; existing downloads are not replaced.";
    });
    private async void ApplyPreview(object sender, RoutedEventArgs e) => await Run(async () =>
    {
        if (_preview is null) return;
        RenderSnapshot(await _quality.ApplyAsync(_preview)); _preview = null;
        PreviewText.Text = "Preferences verified. Restore previous preferences to undo, or Keep verified changes before making another change.";
    });
    private async void RestorePreferences(object sender, RoutedEventArgs e) => await Run(async () =>
    {
        RenderSnapshot(await _quality.RestoreAsync()); _preview = null;
        PreviewText.Text = "Original preferences restored and verified.";
    });
    private async void KeepPreferences(object sender, RoutedEventArgs e) => await Run(async () =>
    {
        await _quality.KeepChangesAsync(); _preview = null;
        PreviewText.Text = "Changes kept after verification. You can now change either quality preference independently.";
    });
}
