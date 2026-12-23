using System.Runtime.InteropServices;
using NAudio.Wave;

namespace WindowsLosslessSwitcher.Services;

public static class PolicyConfigInterop
{
    public static WaveFormat? GetDeviceFormat(string deviceId)
    {
        var policyConfig = CreatePolicyConfig();
        Marshal.ThrowExceptionForHR(policyConfig.GetDeviceFormat(deviceId, defaultFormat: false, out var pointer));

        try
        {
            return pointer == IntPtr.Zero ? null : WaveFormat.MarshalFromPtr(pointer);
        }
        finally
        {
            if (pointer != IntPtr.Zero)
            {
                Marshal.FreeCoTaskMem(pointer);
            }
        }
    }

    public static void SetDeviceFormat(string deviceId, WaveFormat format)
    {
        var pointer = WaveFormat.MarshalToPtr(format);

        try
        {
            var policyConfig = CreatePolicyConfig();
            Marshal.ThrowExceptionForHR(policyConfig.SetDeviceFormat(deviceId, pointer, pointer));
        }
        finally
        {
            Marshal.FreeHGlobal(pointer);
        }
    }

    // The native writer journals these bytes before mutation. Avoid a WaveFormat round trip
    // for the device original: its encoding, valid bits, layout and extension are evidence.
    internal static byte[] GetDeviceFormatBytes(string deviceId)
    {
        var policyConfig = CreatePolicyConfig();
        IntPtr pointer = IntPtr.Zero;
        try
        {
            Marshal.ThrowExceptionForHR(policyConfig.GetDeviceFormat(deviceId, false, out pointer));
            if (pointer == IntPtr.Zero) throw new InvalidOperationException("Device format is unavailable.");
            var length = checked(18 + (ushort)Marshal.ReadInt16(pointer, 16));
            var bytes = new byte[length];
            Marshal.Copy(pointer, bytes, 0, length);
            return bytes;
        }
        finally
        {
            if (pointer != IntPtr.Zero) Marshal.FreeCoTaskMem(pointer);
            if (Marshal.IsComObject(policyConfig)) Marshal.ReleaseComObject(policyConfig);
        }
    }

    internal static void SetDeviceFormat(string deviceId, WaveFormat deviceFormat, WaveFormat mixFormat) =>
        SetDeviceFormat(deviceId, EndpointFormatSupport.SerializeWaveFormat(deviceFormat),
            EndpointFormatSupport.SerializeWaveFormat(mixFormat));

    // One synchronous PolicyConfig call; the two original payloads may be different.
    internal static void SetDeviceFormat(string deviceId, byte[] deviceFormat, byte[] mixFormat)
    {
        NativeEndpointAccess.ParseNativeFormat(deviceFormat);
        NativeEndpointAccess.ParseNativeFormat(mixFormat);
        var devicePointer = Marshal.AllocHGlobal(deviceFormat.Length);
        var mixPointer = IntPtr.Zero;
        try
        {
            mixPointer = Marshal.AllocHGlobal(mixFormat.Length);
            Marshal.Copy(deviceFormat, 0, devicePointer, deviceFormat.Length);
            Marshal.Copy(mixFormat, 0, mixPointer, mixFormat.Length);
            var policyConfig = CreatePolicyConfig();
            try
            {
                Marshal.ThrowExceptionForHR(policyConfig.SetDeviceFormat(deviceId, devicePointer, mixPointer));
            }
            finally
            {
                if (Marshal.IsComObject(policyConfig)) Marshal.ReleaseComObject(policyConfig);
            }
        }
        finally
        {
            Marshal.FreeHGlobal(devicePointer);
            if (mixPointer != IntPtr.Zero) Marshal.FreeHGlobal(mixPointer);
        }
    }

    private static IPolicyConfig CreatePolicyConfig()
    {
        var policyConfigType = Type.GetTypeFromCLSID(PolicyConfigClientClsid, throwOnError: true)
            ?? throw new InvalidOperationException("Unable to resolve PolicyConfig COM type.");
        return (IPolicyConfig)Activator.CreateInstance(policyConfigType)!;
    }

    private static readonly Guid PolicyConfigClientClsid = new("870AF99C-171D-4F9E-AF0D-E63DF40C2BC9");

    [ComImport]
    [Guid("F8679F50-850A-41CF-9C72-430F290290C8")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IPolicyConfig
    {
        [PreserveSig]
        int GetMixFormat([MarshalAs(UnmanagedType.LPWStr)] string deviceId, out IntPtr mixFormat);
        [PreserveSig]
        int GetDeviceFormat([MarshalAs(UnmanagedType.LPWStr)] string deviceId, [MarshalAs(UnmanagedType.Bool)] bool defaultFormat, out IntPtr format);
        [PreserveSig]
        int ResetDeviceFormat([MarshalAs(UnmanagedType.LPWStr)] string deviceId);
        [PreserveSig]
        int SetDeviceFormat([MarshalAs(UnmanagedType.LPWStr)] string deviceId, IntPtr endpointFormat, IntPtr mixFormat);
        [PreserveSig]
        int GetProcessingPeriod([MarshalAs(UnmanagedType.LPWStr)] string deviceId, [MarshalAs(UnmanagedType.Bool)] bool defaultFormat, IntPtr defaultPeriod, IntPtr minimumPeriod);
        [PreserveSig]
        int SetProcessingPeriod([MarshalAs(UnmanagedType.LPWStr)] string deviceId, IntPtr period);
        [PreserveSig]
        int GetShareMode([MarshalAs(UnmanagedType.LPWStr)] string deviceId, IntPtr mode);
        [PreserveSig]
        int SetShareMode([MarshalAs(UnmanagedType.LPWStr)] string deviceId, IntPtr mode);
        [PreserveSig]
        int GetPropertyValue([MarshalAs(UnmanagedType.LPWStr)] string deviceId, IntPtr propertyKey, IntPtr value);
        [PreserveSig]
        int SetPropertyValue([MarshalAs(UnmanagedType.LPWStr)] string deviceId, IntPtr propertyKey, IntPtr value);
        [PreserveSig]
        int SetDefaultEndpoint([MarshalAs(UnmanagedType.LPWStr)] string deviceId, int role);
        [PreserveSig]
        int SetEndpointVisibility([MarshalAs(UnmanagedType.LPWStr)] string deviceId, [MarshalAs(UnmanagedType.Bool)] bool isVisible);
    }
}
