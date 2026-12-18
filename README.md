<p align="center">
  <img src="https://i.ibb.co/Lbhd9j3/metamethod.jpg" alt="MetaMethod v1 logo" width="96">
</p>

<h1 align="center">MetaMethod v1</h1>

<p align="center">
  Luau script executor for the Roblox Android x86_64 client running in Mocktail on Linux.<br>
  No root, no DLL, no modified client.
</p>

<p align="center">
  <a href="https://github.com/twepro823-beep/Metamethodv1/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/twepro823-beep/Metamethodv1/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <a href="https://github.com/twepro823-beep/Metamethodv1/releases"><img alt="Release" src="https://img.shields.io/github/v/release/twepro823-beep/Metamethodv1"></a>
  <img alt="Rust" src="https://img.shields.io/badge/rust-stable-orange.svg">
  <img alt="UNC" src="https://img.shields.io/badge/UNC-87%25-informational.svg">
</p>

<p align="center">
  <a href="README.pt-BR.md">Português (pt-BR)</a> ·
  <a href="docs/architecture.md">Architecture</a> ·
  <a href="docs/limitations.md">Limitations</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <img src="https://i.ibb.co/jPXMJFzb/Sem-t-tulo2.png" alt="MetaMethod v1 editor" width="860">
</p>

> Derived from [VitzS7/luaria](https://github.com/VitzS7/luaria) under the MIT License.  
> Read the [legal notice](docs/legal-notice.md) before using or contributing.

## Preview

| Home (Aero / Light theme) | Editor (Dark theme) |
| --- | --- |
| <img src="https://i.ibb.co/Hf1jcdhW/Sem-t-tulo.png" alt="MetaMethod v1 Home"> | <img src="https://i.ibb.co/jPXMJFzb/Sem-t-tulo2.png" alt="MetaMethod v1 Editor"> |

## What is this

MetaMethod v1 runs Luau scripts inside the Roblox Android x86_64 client running in Mocktail on Linux. It injects through `ptrace` into the already-open process: no root, no DLL, no modified client. The engine compiles the script with the same Luau release as the client's VM, translates the bytecode to the opcodes of this build, and calls the client's real `luau_load` and `luaD_call`.

The project ships a webview UI (served over a local HTTP server on `127.0.0.1`), a GTK4 fallback UI, and a command-line tool.

## Status

- **UNC: 87%** on the last live measurement. We do not promise 100%.
- **sUNC:** an own test suite written from the public contract lives in `scripts/sunc_own.lua` (79 tests); its score is not published yet.
- `debug.setconstant` and `debug.setupvalue` are implemented as natives with a GC write barrier and were validated live on payload 3222 (constant read back, upvalue replaced); `setconstant` still requires the new constant to have the same type as the old one.
- Natives that need runtime hooks (`hookfunction`, `restorefunction`, `getconnections`, `getproto(s)`, `debug.getstack`/`setstack`, ...) are implemented natively on payload 3222; live validation in specific games is ongoing. The exact list of what is pending is in [docs/limitations.md](docs/limitations.md).
- **Detection hardening:** the Luau security bits (`global_State.registryfree` high nibble, the value the client reports to the server through the replication ping) are sampled continuously while a script runs, the payload sites that clear them are disarmed in memory before execution, and a final pass restores them. See [docs/detection.md](docs/detection.md).
- The engine only works with the client build it was validated against. When Roblox updates the client, the engine refuses to run instead of executing wrong code until it is measured again.

## Requirements

| Item | How to get it |
| --- | --- |
| Client open | Mocktail with an experience open (not the menu). `tools/launch.sh <PlaceId>` opens it and waits |
| `luau-compile` from Luau release 735 | `tools/luau.sh` clones and builds it |
| GTK4 and WebKitGTK 6.0 (build only) | A local sysroot (or set `GTK4_SYSROOT`); nothing is installed system-wide |
| Rust stable | `rustup` |

The engine waits for a real `luaD_call` to hook into. If the client is in the menu, execution waits up to 20 s and tries again.

## Build and install

```bash
tools/build.sh                        # metamethod (webview UI) + metamethod-gtk + metamethod-cli
tools/build.sh --bin metamethod-cli   # a single binary
tools/setup.sh                        # one-time setup: ~/.local + Yama/sudoers (single pkexec prompt)
tools/instalar.sh                     # installs to ~/.local (bin, icon, .desktop), no root needed
```

`tools/setup.sh` runs the same install and, once, offers a single `pkexec` prompt that sets `kernel.yama.ptrace_scope=0` and writes a sudoers rule (`NOPASSWD` for the CLI, needed by the Sober/Flatpak bridge). It is idempotent: `--sem-sistema` skips the privileged part and `--sim` only prints what it would do.

Unit tests (no client needed):

```bash
cargo test -p metamethod --lib
cargo test -p metamethod --bin metamethod
```

Prelude test outside the game, with the Luau REPL (see [docs/contributing-a-function.md](docs/contributing-a-function.md)).

## Usage

**UI** (`metamethod`): a window that serves the UI at `127.0.0.1:<port>` with `Home` (execution activity heatmap, recent scripts, changelog), `Editor` (CodeMirror 6, multi-tab, `Ctrl+S`, `Ctrl+F`, file tree with `Scripts` / `Workspace` / `AutoExec`, `Output` & `Problems` console with `noise`/`auto` toggles, `Clients` picker), `Scripts`, `Accounts`, and `Settings` (custom themes including dark and Aero/light styles). The UI reconnects on its own when the client closes and comes back.

**CLI** (`metamethod-cli`):

```bash
metamethod-cli exec script.lua              # run on the open client
metamethod-cli exec script.lua --pid=N      # a specific client
metamethod-cli exec script.lua --ficar      # keep serving the host-to-game channel
metamethod-cli opcodes                      # opcode map of this build
metamethod-cli chunk script.lua --mapa=mapa.txt
```

The other subcommands (`resolve`, `fn`, `xrefs`, `strings`...) are binary analysis tools used during development.

Quick check, with the client inside an experience:

```bash
tools/test_exec.sh scripts/teste_print.lua LUARIA_OK_1
```

## Features

A summary of what is implemented (the exact list is in `assets/prelude.lua`; what is pending is in `docs/limitations.md`):

- Base: `loadstring` (literal inlined; dynamic strings go through the Luau interpreter), `getgenv` wired to the script's globals, `identifyexecutor`, `setclipboard`, `request`/`http_request` through the host-to-game channel.
- Files: `writefile`, `readfile`, `isfile`, `isfolder`, `makefolder`, `delfile`, `delfolder`, `listfiles`, `appendfile` (stored in the `Workspace/` directory).
- Crypt (hashes, AES in non-GCM modes, base64), `lz4compress`/`lz4decompress`.
- Metatables: `getrawmetatable`, `setrawmetatable`, `setreadonly` (through natives in the stub).
- Introspection: `debug.getinfo`, `debug.getconstant(s)`, `debug.getupvalue(s)`, `getgc`, `getinstances`, `getnilinstances`.
- Approximate (partial behavior, documented in `docs/limitations.md`): `Drawing`, `getsenv`, `getrunningscripts`, `getloadedmodules`, `newcclosure`, `cloneref`, `checkcaller`.

Environment variables for diagnostics and tuning: [docs/environment-variables.md](docs/environment-variables.md).

## How it works

Overview in [docs/architecture.md](docs/architecture.md): Luau compilation, opcode translation, ptrace injection, stub and natives, host-to-game bridge, UI and local server.

## Limitations

See [docs/limitations.md](docs/limitations.md). The main ones: long scripts freeze the whole game (there is no safe way to abort in the middle), script errors propagate without a C-side `pcall` by default, and the engine only works with the measured payload (when Roblox updates the binary, the engine refuses instead of running garbage).

## Testing

```bash
cargo test -p metamethod --lib
cargo test -p metamethod --bin metamethod
sed -e '/^--@@PRELUDE@@/r assets/prelude.lua' -e '/^--@@PRELUDE@@/r assets/loadstring.lua' \
    scripts/teste_prelude.lua > /tmp/p.lua && luau /tmp/p.lua
```

The last test prints `OK n/n`. Integration tests (`tools/test_exec.sh`, `tools/unc.sh`) need the live client and are manual; they do not run in CI.

## UI development

Run with the dev flag from the repository root (`LUARIA_DEV=1` / `METAMETHOD_DEV=1`, depending on your env var config) to read `assets/ui/` from disk so CSS and JS changes apply without recompiling. The CodeMirror bundle (`assets/ui/app.js`) is committed; regenerate it with:

```bash
cd assets/ui && npm ci && npm run build
```

## Repository map

| Path | What it is |
| --- | --- |
| `crates/metamethod/src/engine.rs` | engine: connection, loading, remote calls |
| `crates/metamethod/src/opcodes.rs` | Luau dump reading and opcode translation |
| `crates/metamethod/src/hook.rs`, `nativas.rs` | x86-64 stub and client natives |
| `crates/metamethod/src/ponte*.rs` | host-game channel (shared-memory ring) |
| `crates/metamethod/src/violacoes.rs`, `seguranca.rs` | security-bit monitor and hardening of the payload detection sites |
| `crates/metamethod/src/prelude.rs`, `assets/prelude.lua` | executor API |
| `crates/metamethod/src/bin/ui_web.rs`, `bin/ui_web/` | webview UI, local server, state and API |
| `crates/metamethod/src/bin/ui.rs` | pure GTK4 UI (`metamethod-gtk` binary, fallback) |
| `crates/metamethod/src/bin/cli.rs` | `metamethod-cli` |
| `assets/ui/` | UI HTML, CSS and JS |
| `scripts/` | Lua test scripts and the UNC test |
| `tools/` | build, installation, integration tests |
| `docs/` | architecture, environment variables, detection map, limitations, how to contribute |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) first. Contributions must follow the [Code of Conduct](CODE_OF_CONDUCT.md). Found a vulnerability? Do not open a public issue; see [SECURITY.md](SECURITY.md).

## License and third-party code

Code is licensed under [MIT](LICENSE), originally derived from [VitzS7/luaria](https://github.com/VitzS7/luaria) (Luaria contributors). Third-party libraries and their license texts are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Releases and binaries

We do not distribute precompiled binaries. Official releases are published only in this repository. If you find an executable claiming to be MetaMethod v1 on another site, fork or release, be suspicious: it is not ours.

## Disclaimer

Research and education project. Not affiliated with Roblox Corporation, Mocktail, or any other project cited here. Roblox is a registered trademark of Roblox Corporation. Using this violates the Roblox Terms of Use and can get your account banned. Use it at your own risk, on throwaway accounts. We do not accept anti-cheat bypasses or malicious scripts. Details in [docs/legal-notice.md](docs/legal-notice.md).
