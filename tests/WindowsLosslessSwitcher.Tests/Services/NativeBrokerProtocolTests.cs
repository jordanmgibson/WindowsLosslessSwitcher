using System.IO;
using System.Text.Json;
using System.Text.Json.Nodes;
using WindowsLosslessSwitcher.Services;
using Xunit;

namespace WindowsLosslessSwitcher.Tests.Services;

public sealed class NativeBrokerProtocolTests
{
    private const string ValidBoundary = """
        {"event":"boundary","protocol":13,"nonce":11,"agent_pid":22,"agent_created":33,"queue_epoch":44,"source_hz":96000,"held_since_ms":55,"held_since_qpc_us":66}
        """;

    [Fact]
    public void TryBoundary_MapsExactIdentityEpochAndHold()
    {
        using var json = JsonDocument.Parse(ValidBoundary);
        Assert.True(NativeBrokerProtocol.TryBoundary(json.RootElement, out var boundary));
        Assert.NotNull(boundary);
        Assert.Equal(13, boundary.ProtocolVersion);
        Assert.Equal(11ul, boundary.SessionNonce);
        Assert.Equal(22u, boundary.AgentPid);
        Assert.Equal(33ul, boundary.AgentCreated);
        Assert.Equal(44ul, boundary.Epoch);
        Assert.Equal(96000, boundary.SourceRateHz);
        Assert.Equal(55ul, boundary.HeldSinceTickMs);
        Assert.Equal(66ul, boundary.HoldId);
        Assert.Null(boundary.SourceDepth);
        Assert.False(boundary.SourceDepthVerified);
    }

    [Theory]
    [InlineData("event", "\"other\"")]
    [InlineData("event", "12")]
    [InlineData("protocol", "12")]
    [InlineData("protocol", "\"13\"")]
    [InlineData("protocol", "13.5")]
    [InlineData("nonce", "0")]
    [InlineData("agent_pid", "0")]
    [InlineData("agent_created", "0")]
    [InlineData("queue_epoch", "0")]
    [InlineData("held_since_qpc_us", "0")]
    [InlineData("nonce", "-1")]
    [InlineData("nonce", "18446744073709551616")]
    [InlineData("agent_pid", "4294967296")]
    [InlineData("source_hz", "2147483648")]
    [InlineData("held_since_ms", "null")]
    public void TryBoundary_RefusesWrongKindsVersionsAndInvalidIdentity(string property, string value)
    {
        var json = JsonNode.Parse(ValidBoundary)!.AsObject();
        json[property] = JsonNode.Parse(value);
        using var document = JsonDocument.Parse(json.ToJsonString());
        Assert.False(NativeBrokerProtocol.TryBoundary(document.RootElement, out _));
    }

    [Theory]
    [InlineData("event")]
    [InlineData("protocol")]
    [InlineData("nonce")]
    [InlineData("agent_pid")]
    [InlineData("agent_created")]
    [InlineData("queue_epoch")]
    [InlineData("source_hz")]
    [InlineData("held_since_ms")]
    [InlineData("held_since_qpc_us")]
    public void TryBoundary_RefusesMissingRequiredProperty(string property)
    {
        var json = JsonNode.Parse(ValidBoundary)!.AsObject();
        json.Remove(property);
        using var document = JsonDocument.Parse(json.ToJsonString());
        Assert.False(NativeBrokerProtocol.TryBoundary(document.RootElement, out _));
    }

    [Theory]
    [InlineData("null")]
    [InlineData("[]")]
    [InlineData("12")]
    [InlineData("\"boundary\"")]
    public void TryBoundary_RefusesNonObjectJsonWithoutThrowing(string json)
    {
        using var document = JsonDocument.Parse(json);
        Assert.False(NativeBrokerProtocol.TryBoundary(document.RootElement, out _));
    }

    [Theory]
    [InlineData(1)]
    [InlineData(7)]
    [InlineData(4096)]
    public async Task ReadLines_HandlesNewlinesAcrossChunksAndDiscardsUnterminatedEof(int chunkSize)
    {
        using var reader = new ChunkReader("first\r\n\nsecond\nunterminated", chunkSize);
        var received = new List<string>();
        await NativeBrokerProtocol.ReadLinesAsync(reader, line => { received.Add(line); return Task.CompletedTask; }, default);
        Assert.Equal(new[] { "first", "second" }, received);
    }

    [Fact]
    public async Task ReadLines_AcceptsAnExactlyBoundedCompleteLine()
    {
        var line = new string('x', NativeBrokerProtocol.MaximumLineChars);
        using var reader = new ChunkReader(line + "\n", 37);
        var received = new List<string>();
        await NativeBrokerProtocol.ReadLinesAsync(reader, value => { received.Add(value); return Task.CompletedTask; }, default);
        Assert.Equal(new[] { line }, received);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task ReadLines_RejectsOversizedLinesBeforeAcceptingOrReadingTheWholePayload(bool terminated)
    {
        using var reader = new ChunkReader(new string('x', NativeBrokerProtocol.MaximumLineChars * 4) + (terminated ? "\n" : ""), 4096);
        var accepted = false;
        await Assert.ThrowsAsync<InvalidDataException>(() => NativeBrokerProtocol.ReadLinesAsync(reader,
            _ => { accepted = true; return Task.CompletedTask; }, default));
        Assert.False(accepted);
        Assert.InRange(reader.CharactersRead, NativeBrokerProtocol.MaximumLineChars + 1, NativeBrokerProtocol.MaximumLineChars + 4096);
    }

    [Fact]
    public async Task ReadLines_PropagatesCancellationBeforeAcceptingInput()
    {
        using var reader = new ChunkReader("boundary\n", 1);
        using var cancellation = new CancellationTokenSource();
        cancellation.Cancel();
        var accepted = false;
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => NativeBrokerProtocol.ReadLinesAsync(reader,
            _ => { accepted = true; return Task.CompletedTask; }, cancellation.Token));
        Assert.False(accepted);
    }

    private sealed class ChunkReader(string content, int chunkSize) : TextReader
    {
        public int CharactersRead { get; private set; }

        public override ValueTask<int> ReadAsync(Memory<char> buffer, CancellationToken cancellationToken = default)
        {
            cancellationToken.ThrowIfCancellationRequested();
            var count = Math.Min(Math.Min(buffer.Length, chunkSize), content.Length - CharactersRead);
            content.AsMemory(CharactersRead, count).CopyTo(buffer);
            CharactersRead += count;
            return ValueTask.FromResult(count);
        }
    }
}
