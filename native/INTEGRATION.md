# Native queue integration

The opt-in `--native-audio` path connects a source-built Rust metadata observer to the C#
endpoint controller. The broker owns process admission, observation, leases and queue-start
holds. C# owns the single endpoint writer, strict format selection, journal and rollback.
No source files or build outputs from a separate checkout are required.

## Observation and switching

The observer reads encoded queue metadata; it does not decrypt, record, rewrite or resample
audio. Its AudioQueueStart wrapper forwards the original call with the original arguments
and result. The independent native hold expires after 500 ms and fails open when the
controller disappears. The starting queue's actual rate is independent of title lookup,
catalog guesses, UI visibility and GSMTC event timing.

Protocol 13 binds a hold and its release to a random session nonce, agent PID and creation
time, queue creation epoch and hold timestamp. Creation epochs are not playback order;
one queue can start again later. Both shared-memory and file leases require the exact hold
timestamp, so a prior release cannot authorize a later restart of the same queue.

C# arms observation only after it can uniquely route the admitted PID to the selected
Windows endpoint. Follow-default and pinned-device settings remain constraints. Capability
probes run outside held transactions under the same writer gate; the boundary uses cached
native descriptors and never starts an exclusive probe. UI capability refresh uses that
cache in native mode.

The transaction waits at most 100 ms for the shared writer and keeps a 50 ms completion
reserve within the hold budget. It checks identity, selected route, settings, deadline and
held timestamp around the write. A synchronous Windows COM call cannot be cancelled or
given a hard completion deadline; a slow driver can exceed the remaining hold budget.
The native timeout still releases playback, and C# attempts guarded rollback after a failed
or late write. There is no detached setter that can silently finish after an abandoned task.

## Precision and rate policy

Exact source rate is preferred. When unavailable, the native path accepts only a supported
lower integer divisor, never an arbitrary nearest rate or upsample. Nonempty user allowlists
are strict constraints; a list excluding all capabilities does not widen itself.

The writer preserves the device's encoding, valid precision, container and speaker layout.
It patches only rate and average bytes per second in the original mix header. Integer
24-in-32 PCM is treated as 24 valid bits. IEEE float32 has 24 bits of significand precision;
its container width is not advertised as 32 bits of source precision. Ambiguous or unsupported
headers are rejected. Source bit depth is currently unknown, and native observations are
never written into the catalog/recording cache.

Preserving the existing precision avoids introducing additional truncation. It does not
establish that the device can represent an unknown source's full precision. Matching rates
does not establish bit-perfect delivery through Windows' shared mixer. Integer downsampling
changes the PCM and is explicitly labeled converted. The observer does not implement any
audio conversion; Windows/Apple still render the stream.

## Failure and recovery

Before mutation, a write-through journal records the complete original device and mix
headers and the exact attempted headers. Immediately before the setter, the current raw
headers must still equal the captured originals. Both device and mix readbacks must match
their respective targets, including retained encoding/container fields.

On a failed or partial write, each current raw component must still be either its original
or exact attempted payload before rollback is allowed. A third party's different encoding,
layout, precision or rate is not overwritten. Restoration verifies both complete originals.
A pending journal from an unresolved write or process crash blocks further automatic writes.
The app does not replay a previous process's journal blindly at startup; manual review is
required. Completed evidence is retained under the app-data `native-journal` directory.

Protocol errors revoke assumed arming and trigger a fresh route/capability read. A disarm
command only revokes match confidence and is scoped to the agent lifetime, so a concurrent
queue transition cannot prevent revocation. A failed transaction releases only its exact
held start, without asserting that the output matches.

In this initial integration native mode disables standard catalog-driven automatic switching,
watchdog nudges, intro replay and automatic restart for its entire process lifetime. This
prevents stale GSMTC/catalog results from reversing a native decision or transport recovery
from interrupting a deliberately held queue. Unsupported native observation leaves output
unchanged; restart without `--native-audio` for the standard backend. Original-format restore
still uses the shared writer gate. Native mode can be selected with the explicit launch
option or the saved Switching setting. A setting change applies at the next app start,
including sign-in startup; it never changes the writer during playback. Main and tray
readouts show observed source rate separately from Windows output, retaining unknown depth.

## Validation limits

The hardware-free suites exercise supported-rate/depth/layout matrices, exact/integer policy,
strict allowlists, stale identity/routes, duplicate/restarted holds, writer contention,
cancellation, delayed setters, partial failures, verified rollback, raw-header precision and
bounded protocol parsing. CI builds the Rust source and the x64 app bundle; ARM64 retains
the standard backend.

This upstream C#/Rust integration has not yet undergone a live mixed-rate Apple Music run.
Prior timings from a different controller are not transferred to this backend. Audible gap,
DAC relock time, long-run renderer health, sleep/wake, device hotplug and concurrent external
format changes still require controlled hardware testing. A sub-200 ms gap or universal
bit-perfect output is not claimed. Keep this integration experimental until those checks
and upstream review are complete.
