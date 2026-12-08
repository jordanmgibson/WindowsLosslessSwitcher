using System.Windows.Controls;
using System.Windows;
using UserControl = System.Windows.Controls.UserControl;

namespace WindowsLosslessSwitcher.Views.SettingsPages;

public partial class SwitchingPage : UserControl
{
    public SwitchingPage()
    {
        InitializeComponent();
    }

    private void OpenDownloadPlans(object sender, RoutedEventArgs e)
    {
        new DownloadPlansWindow { Owner = Window.GetWindow(this) }.ShowDialog();
    }
}
