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




