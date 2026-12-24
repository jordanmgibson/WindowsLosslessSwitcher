namespace WindowsLosslessSwitcher.Services;

/// <summary>
/// Retries transient session reads without polling a successfully attached session.
/// A newer callback or session lifetime invalidates every older read and its publication.
/// </summary>
internal sealed class SessionMetadataRefresh : IDisposable
{
    private static readonly TimeSpan[] RetryDelays =
    [TimeSpan.FromMilliseconds(100), TimeSpan.FromMilliseconds(250), TimeSpan.FromMilliseconds(500)];

    internal static int MaxReadAttempts => RetryDelays.Length + 1;

    private readonly object _sync = new();
    private readonly Func<TimeSpan, CancellationToken, Task> _delay;
    private object? _session;
    private CancellationTokenSource? _current;
    private bool _resumePending;
    private bool _disposed;

    internal SessionMetadataRefresh(Func<TimeSpan, CancellationToken, Task>? delay = null)
        => _delay = delay ?? Task.Delay;

    internal void SetSession(object? session)
    {
        lock (_sync)
        {
            _session = session;
            _resumePending = false;
            CancelCurrent();
        }
    }

    internal async Task RefreshAsync<T>(
        object session,
        Func<CancellationToken, Task<T>> read,
        Action<T, CancellationToken> publish,
        Action<Exception, int> readFailed,
        bool requestPlaybackResume = false)
    {
        CancellationTokenSource refresh;
        CancellationToken token;
        lock (_sync)
        {
            if (_disposed || !ReferenceEquals(_session, session)) return;
            _resumePending |= requestPlaybackResume;
            CancelCurrent();
            _current = refresh = new CancellationTokenSource();
            token = refresh.Token;
        }

        try
        {
            for (var attempt = 0; ; attempt++)
            {
                token.ThrowIfCancellationRequested();
                T result;
                try
                {
                    result = await read(token);
                }
                catch (OperationCanceledException) when (token.IsCancellationRequested)
                {
                    return;
                }
                catch (Exception ex)
                {
                    // A stale read must not schedule another retry, even if the provider
                    // ignored cancellation while finishing its native call.
                    token.ThrowIfCancellationRequested();
                    readFailed(ex, attempt + 1);
                    if (attempt == RetryDelays.Length) return;
                    await _delay(RetryDelays[attempt], token);
                    continue;
                }

                lock (_sync)
                {
                    if (_disposed || token.IsCancellationRequested ||
                        !ReferenceEquals(_session, session) || !ReferenceEquals(_current, refresh)) return;
                    // Publication is synchronous under the same guard as invalidation.
                    // Its token also guards any artwork continuation started by the publisher.
                    publish(result, token);
                }
                return;
            }
        }
        catch (OperationCanceledException) when (token.IsCancellationRequested)
        {
        }
    }

    // Claim only at delivery, after publishing track metadata. A TrackChanged handler
    // can synchronously start another refresh before the first publisher reaches this point.
    internal bool TryTakePlaybackResume(CancellationToken token)
    {
        lock (_sync)
        {
            if (!_resumePending || token.IsCancellationRequested || _current?.Token != token) return false;
            _resumePending = false;
            return true;
        }
    }

    internal void ClearPlaybackResume(object session)
    {
        lock (_sync)
        {
            if (ReferenceEquals(_session, session)) _resumePending = false;
        }
    }

    public void Dispose()
    {
        lock (_sync)
        {
            _disposed = true;
            _session = null;
            _resumePending = false;
            CancelCurrent();
        }
    }

    private void CancelCurrent()
    {
        _current?.Cancel();
        _current?.Dispose();
        _current = null;
    }
}
