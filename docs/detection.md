# Detection map

Every detection vector found so far in the Roblox client, with the countermeasure
MetaMethod applies and whether it was verified live. Measured per payload: the
engine only knows the client build it was validated against (3222, 2.742.1059).

Status legend: **fixed** (countermeasure applied and verified), **mapped** (understood,
not currently triggered), **open** (exposure exists, no countermeasure yet).

## 1. VM security bits - `global_State.registryfree` high nibble - fixed

Three bits, clean = `0x7`: 28 `vm-operand`, 29 `gc-object`, 30 `bytecode-sig`.
Details and offsets per build: [builds/seguranca.md](builds/seguranca.md).

- Clear-sites on 3222: `0x2719f5b` (bit 30), `0x35fb476` and `0x36019e0` (bit 28).
- Collector reads `[L+0x18]` -> `[G+0x630]` -> `>>28` (`0x473dbe9`).
- The value rides the replication ping to the server (collector -> `PingItem+96`,
  XOR with the ping timestamp). Bits must be clean at read time.
- Countermeasure: `seguranca.rs` finds the clear-sites by immediate + displacement
  (no fixed address) and NOPs them in memory with threads stopped, idempotent,
  only when the live bytes match the payload file. `LUARIA_DESARMAR_SEGURANCA=0`
  disables. The continuous monitor (`violacoes::Monitor`) samples the field while
  the script runs and a final clean pass restores `0x7` with threads stopped.
- Verified live: a 200 ms script that cleared bit 28 ~5 ms in samples 408/408
  clean after the patch.

## 2. Bytecode signature verification - fixed

`loadsafe` verifies Roblox-signed bytecode for chunks of `0x118` bytes or more and
kills the load with "bytecode corrupted". Countermeasure: the compare constant is
rewritten (one byte) when a large chunk is loaded; the verifier still runs. Site
discovered by structure (`achar_site_verificacao`), never by fixed offset.

## 3. Bytecode Auth Check object - mapped

`.rodata` string `"Bytecode Auth Check missing or wrong version."` at `0x32b516`.
x86-64 check: `cmpq $0, 0x3898(%r14); je throw` at `0x64185f7` and `0x641c7bc`.
arm64 0.746 (external note): `ldr x8,[x20+0x3b48]; cbz x8, throw`. Throws only when
the auth-check object is missing; it does not fire in validated executions.

## 3b. Verifier config flags (`LsbOptimizationDetail`, Ed25519) - mapped

External note on a newer build: the server can flip verifier flags that make
unsigned chunks take deeper checks - `LsbOptimizationDetail` enables a hash
check for `sigver == 1`, `LsbEd25519Validation` enables the full Ed25519 check
against the embedded public key, and rejects clear bit 30 and feed
`Crash147727Report`.

On 3222, all of those flag names exist except the Ed25519 one, and the
`LsbOptimizationDetail` value global is `0x744eb08` (default `0`, written by
the registration constructor at `0x1f74010`). Its only reader in the payload is
inside `luau_load` at `0x271a2f7`:

```
cmp eax,1 ; je check        ; sigver == 1
check: cmpb [0x744eb08], 0
       je  skip             ; flag off -> v12 = 0
       call <hash check>    ; v12 = result
```

Our current one-byte compare patch only neutralizes `v12 == 1`; if the flag is
flipped, `v12` may take other values. Hardening (not yet implemented): force
the `je skip` branch (one byte) so the hash path is never taken, regardless of
the server value.

## 4. `/proc/self/maps` scan of `.so` paths - mapped

External note on 2.749.1425: `sub_62CB7A8` walks the mapped libraries; an injected
library whose path ends in `.so` is detected, and renaming it (e.g. `.bin`) avoids
that specific check.

Live state of the client process (3222, Mocktail):

- The executor maps **no library of its own**: the stub lives in the payload's own
  executable tail and the natives in an anonymous page. There is no executor `.so`
  to rename.
- 120 distinct `.so` paths are mapped: host libraries (PipeWire, GTK, SDL,
  WebKit, ...) plus the Roblox stubs and `libroblox.so` from Mocktail's build tree.

## 5. RWX mappings - open

Live `/proc/<pid>/maps` of the client shows:

- `rwxp` over the whole `libroblox.so` mapping (~114 MB): Mocktail maps the payload
  writable and executable (relocations are applied in place and never re-protected).
- One anonymous `rwxp` page (16 KB): executor stub/bridge page.

W^X scans are a standard anti-tamper check and both entries would stand out in a
stock Roblox process, where code is `r-xp` and data `rw-p`. No countermeasure yet;
candidates: `mprotect` the payload back to `r-xp` after relocation, split the
bridge page into RW data + RX code, or map the stub into an existing executable
range.

## 6. LD_PRELOAD / LD_AUDIT - no exposure

An anti-cheat that flags `LD_PRELOAD`-based injection does not apply to this
stack: the executor injects with `ptrace` and a hand-written stub, and nothing is
preloaded. Checked: the live client environment has no `LD_PRELOAD`, `LD_AUDIT`
or `LD_LIBRARY_PATH`; Mocktail's source contains no reference to them; the 3222
payload has no `LD_PRELOAD` string (only `LD_LIBRARY_PATH=` for its own child
processes).

## 7. Anti-debug (`TracerPid`, ptrace) - open during execution

While the executor is attached, the client is ptraced: `/proc/<pid>/status`
shows `TracerPid` != 0 for the attached threads, and `ptrace_scope` must be 0
(or the tracer must be a parent) for the attach to work at all. Between
executions the threads are detached and `TracerPid` returns to 0.

Crashpad, the crash reporter linked into the payload, also carries a
ptrace-scope probe: the string
`PtraceScope crashpad::(anonymous namespace)::GetPtraceScope()` sits at
`0x254b39` (the function name starts at `0x254b66`) inside a block of
crashpad symbol-name strings. It has no code or data xref in the 3222 payload
(`metamethod-offsets refs 0x254b66` -> 0 callers, 0 data refs), so it was not
followed further. On Linux this probe reads
`/proc/sys/kernel/yama/ptrace_scope`; Yama has to be disabled for the
gdb/`/proc/<pid>/mem` work anyway, so it does not distinguish a normal run
from an attached one by itself.

## 8. PlayerDeviceTrust (2.747+) - mapped on 24086

The 2.749 payload (24086) contains a device-trust cluster that the 3222 payload
(2.742) does not have. Strings present in `libroblox.so`:

- flag and tuning: `EnablePlayerDeviceTrust`,
  `PlayerDeviceTrustCallbackTimeoutMilliseconds`;
- API surface: `EvaluatePlayerDeviceTrust`, `PlayerDeviceTrustDecision`,
  `PlayerDeviceTrustLevel`, `PlayerDeviceTrustMeasures`,
  `DeviceTrustLevelReplicated`, `PlayerDeviceTrustEvaluation`,
  `PlayerDeviceTrustSessionExclusion`;
- rejection and logging: `{"reason":"PlayerDeviceTrustRejected"}`,
  `[DFLog::PlayerDeviceTrust] userId={}: kicked with the custom message`,
  `...: disconnected with connection error`,
  `...: EvaluatePlayerDeviceTrust timed out, accepting`,
  `EvaluatePlayerDeviceTrust is not enabled`,
  `accepted without EvaluatePlayerDeviceTrust`.

The rejection message path is the function at `0x55e0fe3` (the JSON string is
referenced at `0x55e1117`). Its decision state machine moves a connection state
field `+0x24` from `2` (Pending) to `3`, and consults runtime globals
(`0x716dc30`, `0x716dc38`, byte `0x716d9a8` - 523 references, a shared settings
byte, so not the flag itself).

Not closed here: the flag's default and whether the server enables it at
runtime. The `EnablePlayerDeviceTrust` string has no code xref on 24086 (flags
are registered through a data table), so the value must be read from a live
2.749 session. The `accepted without EvaluatePlayerDeviceTrust` string suggests
the flag-off path accepts the player without evaluation.

## 9. 2.749 (24086) at a glance

What carries over to the newest x86_64 build, measured on the payload file:

| Item | 2.742 (3222) | 2.749 (24086) |
|---|---|---|
| `L->global` / `registryfree` | `0x18` / `0x630` | `0x48` / `0x628` |
| Bit-clear sites | `0x2719f5b` (30), `0x35fb476`+`0x36019e0` (28) | `0x23fcc8f` (30), `0x343d0b6`+`0x3443839` (28) |
| Bytecode versions accepted | `[3..14]`, types `[1..3]` | `[3..14]`, types `[1..3]` |
| `LsbOptimizationDetail` string | `0x25d57c` (code xrefs) | `0x271c03` (data table only) |
| `Bytecode Auth Check...` string | `0x32b516` | `0x34871b` |
| `Crash147727ReportPerMyriad` string | `0x2cd75f` | `0x2e65e3` |
| PlayerDeviceTrust cluster | absent | present (§8) |

The three-AND mechanism for the security bits is unchanged; the verifier and
crash-report machinery is present but its flags are only reachable at runtime
on 2.749. Cordial's store on this machine holds 2.749.0.1427, the newest
x86_64 build (2.750 ships arm64 only - see `builds/2750.md`).

### Fields proven live while testing the executor on 2.749

- `luaD_call` is `0x246d23c`: it starts with the same prologue as the 3222
  `luaD_call` (`55 48 89 e5 41 57 41 56 41 55 41 54 53 50`) and was entered
  ~2.6k times in 6 s. The resolver's old heuristic had picked `0x276f742`,
  which is entered 0 times - the counter enumeration (`LUARIA_CONTAR=1`) is
  what proved it cold.
- `nCcalls` is at `L+0x18` (the increment inside `luaD_call`), `top` at
  `+0x60`, `stack_last` at `+0x40`.
- `TValue.tt` stays at `+0xc`, but the tag enum changed: a function is `7`
  (3222 uses `8`), measured by dumping the loaded closure's TValue. The
  number tag remains `3`.
- The native block has no derived profile for this build: applying the 3222
  addresses to 2.749 killed the client, so it is refused when the payload is
  2.749.
- A killed exec (SIGTERM) can leave every client thread ptrace-stopped
  (`T`, `TracerPid: 0`); `kill -CONT` recovers it. The CLI should detach on
  SIGTERM.
- Live flag globals on 3222 (constructor-default method, read from the running
  client): `LsbOptimizationDetail` @ `0x744eb08` = 0,
  `LockViolationScriptCrash` @ `0x7451e68` = 0,
  `RuntimeInjectorTelemetryThrottleHundredthsPercent` @ `0x732f4f8` = 10000
  (100%, see §11). The device-integrity accessor
  (`0x1ea7848`) never runs under Mocktail (gdb breakpoint on `+0x1ea79cf`:
  0 hits in 150 s on a mapped, joining client), so attestation is a
  real-device vector.

## 10. IntegrityCheckedProcessor - integrity entry queue (3222)

Five instantiations of `IntegrityCheckedProcessor::onRemoteEventFromClient`
are in the 3222 payload. They were located by matching the call sites of the
event strings against `.eh_frame` FDE ranges (the payload is stripped):

| FDE range | size |
|---|---|
| `0x44b787c..0x44b85f0` | `0xd74` |
| `0x4544830..0x454631e` | `0x1aee` |
| `0x456b116..0x456b964` | `0x84e` |
| `0x45852fe..0x4586089` | `0xd8b` |
| `0x56f953e..0x56fa878` | `0x133a` (also contains AnalyticsService strings) |

All five reference the same event vocabulary (string addresses, `.rodata` is
identity-mapped):

- `FailedToDeserializeBatchEvent` `0x3e3cef`
- `IntegrityQueueExceeded` `0x23f5b0`
- `NotTrustedPlayerEntryTooLarge` `0x2cc51f` (the trusted variant is the
  suffix at `0x2cc522`/`0x457087`, selected by length `0x1a` vs `0x1d`)
- `NotTrustedPlayerFailedToDeserialize` `0x2944bd`
- `TooManyEntriesInRemoteEvent` `0x4a9b5e`
- `TrustedPlayerEntryTooLarge` `0x2cc522`/`0x457087`
- `TrustedPlayerFailedToDeserialize` `0x2944c0`/`0x30304f`

The `[DFLog::IntegrityCheckedProcessor]` log lines (`0x23f5c7`, `0x25c467`,
`0x38fe99`, `0x40046e`) spell out the per-player policy:

- `onRemoteEventFromClient entered, processor: {} playerId: {}`
- `player trusted, direct add, processor: {} userId: {}`
- `player integrity for processor: {} userId: {} is untrusted, ignoring entry`
- `player integrity for userId: {} is unknown, allowing due to override`

The entry queue is a bounded per-player list at `processor+0x2c8` (node
element `0x20` bytes, running count incremented at `node+0x20`). Its capacity
comes from a virtual call (`vcall *0x18`). When `size >= capacity` the code
takes a random index (`divq 0x20(%r12)`, i.e. `rand % count`), overwrites that
slot with the new entry when the index is in range, and then emits
`IntegrityQueueExceeded` (e.g. at `0x44b81f6`). That is reservoir-style
replacement of a full queue, not a hard rejection.

The shared emitter is `0x44bedd9`: `(channel_ptr, channel_len, message,
message_len, throttle)`, where `throttle` is in hundredths of a percent.
`0x2710` (10000) skips the roll entirely; otherwise it emits only when
`rand() % 10000 < throttle` (`0x44bee15..0x44bee40`). Every
`IntegrityQueueExceeded` call site passes `0x2710`.

Caveat: the function name is the server receive path and this is shared engine
code. Its presence in `libroblox.so` does not prove it runs in the client;
it is documented as a surface, not a client-side detection.

## 11. Runtime injector telemetry throttle flag (3222)

`RuntimeInjectorTelemetryThrottleHundredthsPercent` is at `0x21c5ad`
(length `0x31`). Its registration block is at `0x2edff36`:

- value global `0x732f4f8` initialised to `0x2710` (10000 = 100%);
- name pointer stored at `0x732f500`, length `0x31` at `0x732f508`;
- callback `0x2ed6dd0` stored at `0x732f510`; the callback tail-jumps to
  `0x2246444` with `(rdi=0x79a9478, rsi=name, rdx=&value, ecx=2, r8d=3)`.

Read live from the running client (pid 174608, payload base
`0x7ff798580000`): `0x732f4f8` = `10000`, the name pointer resolves to
`base+0x21c5ad`, the length is `0x31` and the callback to `base+0x2ed6dd0`.
Only the registration block references the value directly; consumers go
through the hash-keyed flag registry, so there are no static consumer xrefs.
The unit (hundredths of a percent, 10000 = 100%) is the same convention the
throttled emitter in §10 uses, which is consistent with telemetry being
rate-limited by this flag, though the link between the two is not proven.





## 12. Integrity-cluster strings triaged (3222)

Several strings found while mapping the integrity cluster are not separate
detection vectors. Each was checked with `metamethod-offsets refs` and the
referencing code:

- `Restored data doesn't match checksum` `0x23983d` is a zstd error name
  (`ZSTD_error_checksum_wrong`), reached through the zstd error-string jump
  table around `0x306f7xx`. Its neighbours are `Corrupted block detected`,
  `Version not supported`, `Frame requires too much memory for decoding`,
  `Unsupported max Symbol Value : too large`, and so on.
- `ModifiedState` `0x23ec04` is a reflected property name: its only data ref
  `0x1e5ad80` passes it as a name argument to `0x35993f0` with a descriptor
  at `0x741ac80`.
- `StreamingEnabledIntegrityMode` `0x269ae5` is one entry in a descriptor
  table (stored at `0x76c1a08`), not a flag with a value global.
- `Integrity Mode: ` `0x25e49e` is a log prefix: at `0x26911f2` it is
  concatenated (`0x4a1f95a`) with `StreamingIntegrityMode` (`0x48fdab`) and
  logged (`0x26808a4`). `StreamingIntegrityMode` is consulted by name at
  `0x65c815e`/`0x65c84ca` (`0x23abb5e`) and `0x4a26874` (`0x24c79c8`); its
  values and what they enable were not traced here.
- `integrity_check` `0x2394e5` and
  `engine_telemetry_batch_checksum.proto` `0x23a249` have no code or data
  xrefs in this payload.

## 13. Client device-integrity API surface (AccountProtocol) - 3222

The payload registers a script-facing API table around `0x76d1368` that binds
device-integrity calls to `RBX::IAccountProtocol`.

| descriptor | name (string VA) | registered as | native callback |
|---|---|---|---|
| `0x76d1368` | `GetDeviceIntegrityToken` (`0x31097d`) | `Function` (`0x453a38`) via `0x2e93926` | `0x6798432` |
| `0x76d1408` | `GetDeviceIntegrityTokenYield` (`0x310995`) | `YieldFunction` (`0x3fc736`) via `0x2e93926` | `0x679852c` |
| `0x76d14a0` | `DeviceAccessTokenAvailable` (`0x528852`) | via `0x6794498` | `0x679871a` |
| `0x76d1538` | `GetDeviceAccessToken` (`0x4808ab`) | via `0x6794498` | - |
| `0x76d15d0` | `GetCredentialsHeaders` (`0x3d5170`) | via `0x6794594` | - |

The callbacks obtain a singleton through `0x2431e16` (lazy-init guard
`0x7640740`, object `0x7640718`) and dispatch through virtual slots `*0x20`
(token), `*0x28` (availability), `*0x30` (yield variant) and `*0x40`
(access token / credential headers). Read live from the running client, the
singleton's typeinfo names
`RBX::Subsystem<RBX::IAccountProtocol, true>::startup<RBX::SubsystemDefaultFactory<RBX::IAccountProtocol>>(void)::SubsystemHandleImplForT`,
so the backing interface is `IAccountProtocol`.

Related names in the payload: the JNI entry points
`Java_com_roblox_universalapp_account_JNIAccountProtocol_getGetIntegrityTokenMethodName`
(`0xde27`) and `..._getDeviceIntegrityAvailableMethodName` (`0xde7e`), and the
C++ symbols `AccountProtocolCore::getDeviceIntegrityToken`,
`getDeviceIntegrityTokenYield` and `deviceIntegrityAvailable`.

Only the registration block itself references the descriptor table
(`0x1ea6e4f`, `0x1ea6ea7`, `0x1ea772e`), so which Luau environment receives
these functions is not established statically. The async token path is gated
by `EnableAsyncDeviceIntegrityTokenRetreival` (`0x26aa31`): its accessor
(`0x1ea7848`) never ran under Mocktail (0 breakpoint hits at `+0x1ea79cf`
in 150 s on a mapped, joining client), so the real-device behaviour remains
unmeasured.

## 14. StreamingIntegrityMode is a Workspace property

`StreamingIntegrityMode` (`0x48fdab`) is not a hidden flag: the payload has
`RBX::Reflection::EnumDesc<RBX::Enums::StreamingIntegrityMode>` (`0xbf83e8`)
and `RBX::Reflection::EnumPropDescriptor<RBX::Workspace, ...>` (`0xc6c349`,
`0xc6c3a2`, `0xc6c42a`). It is a normal Workspace property, logged as
`Integrity Mode: <value>` (`0x26911f2`) and reported numerically as
`StreamingIntegrityMode_%d` (`0x5966bc`). The `_serverStreamingIntegrityMode`
and `ServerStreamingIntegrityMode` strings are its server-side counterparts.
What each enum value enables on the client was not traced here.
