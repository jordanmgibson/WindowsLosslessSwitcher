using System.IO;
using System.Text.Json;
using WindowsLosslessSwitcher.Models;

namespace WindowsLosslessSwitcher.Services;

/// <summary>Only metadata from our private child pipes crosses this boundary.</summary>
internal static class NativeBrokerProtocol
{
    internal const int MaximumLineChars = 16384;
    internal static bool TryBoundary(JsonElement json, out NativeBoundaryEvent? boundary)
    {
        boundary = null;
        try
        {
            if (json.GetProperty("event").GetString() != "boundary") return false;
            if (json.GetProperty("protocol").GetInt32() != 13) return false;
            boundary = new NativeBoundaryEvent(json.GetProperty("protocol").GetInt32(),
                json.GetProperty("nonce").GetUInt64(),
                json.GetProperty("agent_pid").GetUInt32(),
                json.GetProperty("agent_created").GetUInt64(),
                json.GetProperty("queue_epoch").GetUInt64(),
                json.GetProperty("source_hz").GetInt32(),
                json.GetProperty("held_since_ms").GetUInt64(),
                HoldId: json.GetProperty("held_since_qpc_us").GetUInt64());
            return boundary.SessionNonce != 0 && boundary.AgentPid != 0 &&
                boundary.AgentCreated != 0 && boundary.Epoch != 0 && boundary.HoldId != 0;
        }
        catch (Exception ex) when (ex is KeyNotFoundException or InvalidOperationException or FormatException or OverflowException)
        { return false; }
    }

    // ReadLineAsync alone can allocate without a bound before a malformed child line ends.
    internal static async Task ReadLinesAsync(TextReader reader, Func<string, Task> accept, CancellationToken token)
    {
        var buffer = new char[4096];
        var pending = new System.Text.StringBuilder();
        while (true)
        {
            var count = await reader.ReadAsync(buffer.AsMemory(), token);
            if (count == 0) return;
            for (var i = 0; i < count; i++)
            {
                if (buffer[i] == '\n')
                {
                    if (pending.Length > 0) await accept(pending.ToString().TrimEnd('\r'));
                    pending.Clear();
                }
                else
                {
                    if (pending.Length >= MaximumLineChars)
                        throw new InvalidDataException("Native broker line exceeded its metadata limit.");
                    pending.Append(buffer[i]);
                }
            }
        }
    }
}
