using System.Windows;
using WindowsLosslessSwitcher.Models;
using WindowsLosslessSwitcher.Services;

namespace WindowsLosslessSwitcher.Views;

public partial class DownloadPlansWindow : Window
{
    private readonly DownloadIntentStore _store = new();
    public DownloadPlansWindow() => InitializeComponent();
    private void Perform(Action action)
    {
        try
        {
            action();
            var snapshot = _store.Read();
            Plans.ItemsSource = snapshot.Jobs;
            PlanStatus.Text = $"{snapshot.Jobs.Count} saved plans. No Apple Music download commands were sent.";
        }
        catch (Exception ex) { PlanStatus.Text = ex.Message; }
    }
    private void Change(Action<Guid> action) => Perform(() =>
    {
        if (Plans.SelectedItem is not DownloadPlanningIntent plan) throw new InvalidOperationException("Choose a plan first.");
        action(plan.Id);
    });
    private void ReadPlans(object sender, RoutedEventArgs e) => Perform(() => { });
    private void PausePlan(object sender, RoutedEventArgs e) => Change(id => _store.Pause(id));
    private void ResumePlan(object sender, RoutedEventArgs e) => Change(id => _store.Resume(id));
    private void CancelPlan(object sender, RoutedEventArgs e) => Change(id => _store.Cancel(id));
}
