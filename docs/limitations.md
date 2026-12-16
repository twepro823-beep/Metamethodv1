# Limitations

Português (pt-BR): [limitations.md](pt-BR/limitations.md)

What does not work, works only partly, or depends on work not yet done. Measured per payload: the engine only knows the client binary it was validated against, and this list applies to that build.

## Structural

- **Fixed payload.** The engine validates the entry points before using them. If Roblox updates the client, the engine fails loudly with a message instead of executing wrong code. Every update needs a new measurement.
- **Platform.** Linux only, with the Android x86_64 client running in Mocktail. There is no support for Windows, macOS, iOS or the desktop client.
- **Long scripts freeze the game.** The remote call holds all threads until it returns. Aborting in the middle is not safe: `luaD_call` was taken in the middle of the game's stack, and a forced return corrupts the state. Keep scripts short.
- **Main thread.** The engine refuses `Main`, because the remote call holds the renderer while it waits. It waits for a script thread (`RBX Worker`).
- **No C-side `pcall` by default.** Script errors propagate through the game's `luaD_call`. `LUARIA_WRAP=1` wraps the script in `pcall`.
- **Capability comes from an elevated identity.** The captured thread starts with fewer permissions than the main one. `LUARIA_IDENTIDADE` (default `8`) writes the identity and the capability mask directly onto the coroutine that runs the chunk, before the first line of user code; the same identity is inherited by callbacks scheduled with `task.delay`. `Instance.new`, `GetService("Players")`, `LocalPlayer`, `CurrentCamera` and `httpGet` then work both in the script and inside those callbacks. It is not the main thread's identity: services the client protects from that level (for example `CoreGui`) still return `nil`. `LUARIA_IDENTIDADE=0` leaves the chunk sandboxed.
- **Natives follow the payload.** Native addresses and layouts are measured per payload and kept as profiles (20836 and 3222). The engine selects the profile by matching the live `lua_setmetatable`/`lua_pushnil` prologues and refuses the block when neither fits. A native whose ABI was not derived for the selected payload is published as `nil` instead of being pointed at a wrong routine. On payload 3222 every native routine is enabled and validated live: `getrawmetatable`, `setreadonly`, `setrawmetatable`, `getconstant`, `getupvalue`, `debug.setupvalue`, `getscriptbytecode`, `getscriptclosure`, `getgc` (and the APIs built on it, such as `getnilinstances`, `getsenv`, `getrunningscripts` and `getloadedmodules`) and the host bridge natives. The 3222 GC layout was measured live (`tt` at +0, `marked` at +1, collector mask at `global+0`, `Table.array` at +0x18) and the walk uses that payload's own visitor callback. The bytecode natives read the container from the script object (`obj+0x118` for a ModuleScript, `obj+0x170` for a LocalScript), decrypt it (`"RSB1"` + size + zstd) and call the client's own decompressor and `luau_load`; a script without a loaded container returns `nil`. They stay off on 20836 and for any payload without the measured decompressor/loader prologues.
- **Large chunks.** Chunks of `0x118` bytes or more go through the client's Roblox signature check and would be refused. The engine rewrites the comparison inside the loader to a value the verifier never returns; it is a one-byte patch, idempotent, and only applied when the chunk reaches that threshold. Smaller chunks bypass the check entirely.
- **Retry.** If the stopped thread is in a state the loader does not accept, the attempt fails and the engine tries again, up to 3 times.

## Behavior differences

- **Dynamic `loadstring` is slow.** The Luau interpreter runs about 10 times slower than native code in loops and calls. `loadstring` with a literal is compiled by the host and runs natively.
- **`HttpGet` with a runtime URL.** A literal `game:HttpGet("...")` is downloaded and inlined by the host before compilation. Any other argument (a variable, a concatenation, or a literal whose download failed) is rewritten to the `HttpGet` global, which fetches through the `request` bridge while the script runs. The client has no `game.HttpGet` of its own.
- **Native errors have no line.** Errors from `error`/`assert` show `name:line`; native errors (indexing nil, arithmetic on nil) point at the interpreter, without the script's line.
- **Non-tail recursion** overflows at about 3500 levels (native reaches about 20000). Tail calls are constant.
- **Error line numbers** only match before the first rewrite of an inlined `loadstring`.
- **File writes** only reach disk while the UI is open: the UI reads the client log and applies the writes. `luaria-cli` alone does not write. Files above 4 MB are kept in the session's memory only (readable and appendable in the same run), because streaming them as log lines would cost tens of thousands of prints.
- **`request`** fails with `host not responding (open the UI)` if neither the UI nor `luaria-cli --ficar` is running.
- **`getsenv`** fails in some UNC scripts ("script has no environment"): the environment was already collected from the GC.

## Approximate

These functions exist and cover common cases, but do not reproduce the real behavior in every detail:

- `Drawing`: Frame, TextLabel and ImageLabel become objects inside a ScreenGui. Filled Triangle and Quad come out as outlines only.
- `newcclosure`: a closure built on `coroutine.wrap`. An error inside kills the closure; no recursion or yield.
- `getrunningscripts`, `getloadedmodules`: heuristics. They find script envs through the GC; a user table with a `script` field also counts. `getloadedmodules` lists modules with a live env, not the `require` history.
- `getinstances`, `getscripts`, `getnilinstances`: DataModel tree and parentless instances taken from the GC.
- `gethiddenproperty`: reads the property natively via `PropertyDescriptor` (including `Color3uint8`, `BinaryString`, `SharedString`, `NetAssetRef`, `AssetContentMap`, `Enum`, and standard types), falling back to `UGCValidationService:GetPropertyValue` when needed. `sethiddenproperty` and `setscriptable` are also implemented natively on payload 3222.
- `compareinstances`: compares the Instances directly (`cloneref` already returns the real Instance, not a proxy).
- `checkcaller` always returns `true`.
- `getthreadidentity`/`setthreadidentity` store a number; they do not change the thread's real capability.
- `hookmetamethod` on userdata (only `__namecall`, payload 3222) has three visible differences: the value returned in place of the original is a Lua wrapper, so `iscclosure` reports `false` and it is not `==` to the real metamethod; the first call disables the client's direct-namecall fast path for that userdata tag, and the VM rewrites the callsite to the slow path (the rewrite is permanent, so restoring the metatable afterwards is what actually unhooks); and only the tag's cached `namecalltm` is cleared, never the C trampoline. `hookmetamethod` on tables is unaffected.
- `getnamecallmethod` only reports a method inside a `__namecall` hook installed by the executor (a Lua counter tracks the nesting). Outside one it returns `nil`: the client never clears `lua_State.namecall` when the namecall returns, so the field alone would report a stale method.
- **`fireproximityprompt` may take the client down.** It is implemented in Lua with `ProximityPrompt:InputHoldBegin()`. On payload 3222 the sUNC test that calls it on a fresh `Part`/`ProximityPrompt` crashed the client in the VM; the same batch completes with that test skipped. Treat it as unsafe until the call is measured from a normal game thread.
- `debug.getconstant(s)`: the constant table comes out with `-O0`. The UNC test expects `-O1`, and going back to `-O1` breaks the VM (FASTCALL). That is why both fail in UNC.

## Pending native code

These need a new stub written by hand and validated live, one function at a time:

`replicatesignal`, `getcallbackvalue`, `getcustomasset`.

Implemented natively on payload 3222 (pending/ongoing live validation in specific games): `hookfunction`, `restorefunction`, `filtergc`, `getconnections`, `firesignal`, `fireclickdetector`, `firetouchinterest`, `getscripthash`, `debug.getproto(s)`, `debug.getstack`, `debug.setstack`, `sethiddenproperty`, `setscriptable`, `getclipboard`, `setclipboard`.

`decompile` is implemented on top of `getscriptbytecode`: it posts the bytecode to the Tovek `web-server` (`http://127.0.0.1:3000/decompile`, overridable with `LUARIA_DECOMPILADOR`) and returns the Luau source. The host allows exactly that URL on loopback, with `--noproxy`; every other local address stays blocked. Without the server running, `decompile` raises an error, and the `request` size limit (768 KiB of response) applies to the decompiled source.

## Host-to-game channel

`WebSocket` and `queue_on_teleport` are implemented via the host bridge. `rconsole*` and `messagebox` remain pending.

## Not planned

- Anti-cheat bypass. if is not an luau violation, luau violations need to to be fixed an patched.

## Experimental

`debug.setconstant` and `debug.setupvalue` are implemented as natives with a GC write barrier. `setconstant`, `setupvalue`, `getconstant` and `getupvalue` were validated live on payload 3222: the constant reads back, `setupvalue` replaces the captured upvalue, and the frozen-table/`setrawmetatable` paths flip the engine's own flags. `setconstant` requires the new constant to have the same type as the old one and errors otherwise.
