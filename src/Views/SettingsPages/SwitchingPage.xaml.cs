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

    private void OpenAppleMusicQuality(object sender, RoutedEventArgs e)
    {
        var quality = new WindowsLosslessSwitcher.Views.AppleMusicQualityWindow { Owner = Window.GetWindow(this) };
        quality.Show();
    }
}
