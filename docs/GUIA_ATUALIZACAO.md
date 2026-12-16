# Guia Prático de Atualização de Offsets e Funções (Mocktail / `libroblox.so`)

Este guia documenta a versão atual do Mocktail instalada na máquina, todas as âncoras, estruturas e funções nativas do Luaria, **onde achar cada uma** no `libroblox.so` novo e as **dicas práticas** para atualizar sem quebrar ou crashar o cliente.

---

## 1. Versão Atual do Mocktail (Referência `3222`)

Lido de `~/.local/share/mocktail/current.json`:

| Campo | Valor |
|---|---|
| `version_name` | `2.742.1059` |
| `version_code` | `3222` |
| `payload_id` | `3222-a67a91ef96c700c0730acd36a250c2f93cfafbc1` |
| `elf_build_id` | `a67a91ef96c700c0730acd36a250c2f93cfafbc1` |
| `payload_path` | `~/.local/share/mocktail/payloads/3222-a67a91ef96c700c0730acd36a250c2f93cfafbc1/libroblox.so` |
| ABI Reference (Mocktail) | `/usr/share/mocktail/metadata/roblox_host_abi_reference.json` |

> [!TIP]
> O Luaria descobre o payload ativo em `crates/luaria/src/lib.rs` (`payload_ativo()`): primeiro tenta Tipsy (`active.json`), depois Mocktail (`current.json` Flatpak ou `~/.local/share/mocktail/current.json`), depois Sober/Cordial.

---

## 2. Ferramenta Automática Primeiro (`luaria-offsets`)

Antes de abrir `objdump` na mão, rode o `luaria-offsets` comparando a build de referência (`3222`) com o `libroblox.so` novo (`$B`):

```sh
A=~/.local/share/mocktail/payloads/3222-a67a91ef96c700c0730acd36a250c2f93cfafbc1/libroblox.so
B=/caminho/para/novo/libroblox.so

CARGO_TARGET_DIR=$HOME/.cache/luaria-target cargo build --release --bin luaria-offsets
BIN=$HOME/.cache/luaria-target/release/luaria-offsets

$BIN resolver "$B"      # Âncoras da VM (vm::Anchors), off_registry e tabelas de opcodes
$BIN mapa "$A" "$B"     # Todas as funções do Perfil (nativas.rs) + tabela de campos provados
$BIN layout "$A" "$B"   # Offsets de lua_State / Closure / TString / Table
$BIN seguranca "$B"     # Identidade, capabilities e registryfree
$BIN initarray "$B"     # .init_array via relocações
$BIN sidecar /usr/share/mocktail/metadata/roblox_host_abi_reference.json "$A" "$B"
```

Se uma função específica falhar no `mapa`, use busca pontual por janela/assinatura:
```sh
$BIN sig "$A" <VA_NA_3222> 24 "$B"
$BIN refs "$B" <VA_ALVO>
```

---

## 3. Lista 1 — Âncoras Automáticas da VM (`crates/luaria/src/vm.rs`)

Estas são resolvidas em tempo de execução por `vm::resolve_com`, **não** precisam de VA fixo, mas se alguma retornar `None` na build nova, veja onde achar:

| Âncora (`Anchors`) | VA na `3222` | Como achar na build nova |
|---|---|---|
| `luau_load_wrapper` | `0x3608610` | Xref da string `"%s: bytecode type version mismatch (expected [%d..%d], got %d)"` em `.rodata`. |
| `luau_load` | `0x2719d32` | **Atenção:** a função que referencia a string acima é o formatador/wrapper. O `luau_load(L, nome, dados, tam, env)` real é o alvo da chamada de **5 argumentos** dentro dela. |
| `lua_g_typeerror` | — | Xref da string `"attempt to index %s with '%s'"`. |
| `lua_resume` | `0x35f97dd` | Xref da string `"cannot resume dead coroutine"`. |
| `lua_d_call` | `0x271acc5` | Função com mais xrefs contendo `mov eax, [rdi+d]; inc eax; mov [rdi+d], ax; cmp eax, 0xC8` (`nCcalls == 200`). |
| `lua_pushcclosurek` | `0x26c48cb` | Prólogo de 32 bytes (único no ELF). |
| `lua_pcall` | — | Scanner de prólogo em `vm.rs::resolve_lua_pcall`. |
| `lua_d_throw` | — | Chamada de erro dentro de `luaD_call` (`nCcalls` overflow -> `"C stack overflow"`). |
| `push_property` | — | `vm.rs::resolve_push_property` (via xref de propriedade). |
| `find_property_descriptor` | — | `vm.rs::resolve_find_property_descriptor`. |
| `operator_delete` | `0x1e18ce8` | Chamada de limpeza após `push_property` (`test rdi, rdi; je ...`). |
| `off_registry` | `0x620` | Padrão em `index2addr`: `cmp esi, -10000 (0xffffd8f0); jne rel8; mov eax, <off_registry>` (`81 fe f0 d8 ff ff 75 ?? b8 <u32>`). `registryfree = off_registry + 0x10`. |

---

## 4. Lista 2 — Funções do `Perfil` (`crates/luaria/src/nativas.rs` -> `PERFIL_3222`)

Se o `luaria-offsets mapa "$A" "$B"` não bater alguma função por prólogo alterado, procure assim:

| Campo no `Perfil` | VA na `3222` | Onde / Como achar na build nova |
|---|---|---|
| `getmetatable` (`lua_getmetatable`) | `0x35f3b14` | Slot `0xb8`. Lê `TValue` do stack (`index2addr`), checa `tt == TTABLE` / `TUSERDATA` e lê `metatable`, ou `global->mt[tt]`. |
| `setmetatable` (`lua_setmetatable`) | `0x26c4d14` | Slot `0xc0`. Verifica `nargs >= 2`, lê `L->base` e `L->top`, grava `metatable` em `Table`/`Udata` ou `global->mt[tt]`. |
| `pushnil` (`lua_pushnil`) | `0x26c52c6` | Slot `0xc8`. Escreve `tt = 0` em `L->top`, incrementa `L->top += 0x10`, checa `L->top >= L->stack_last` para `luaD_growstack`. |
| `pushcclosurek` (`lua_pushcclosurek`) | `0x26c48cb` | Slot `0xd0`. Aloca `Closure` com `isC = 1`, `nupvalues`, ponteiro C, `cont` e `debugname`. |
| `createtable` (`lua_createtable`) | `0x26c4492` | Empurra nova `Table` em `L->top` com `narray` e `nhash`. Tem `mov rax, [rdi+global]; mov rcx, [rax+totalbytes]; cmp rcx, [rax+GCthreshold]` no prólogo. |
| `visitgco` (`luaM_visitgco`) | `0x35f5b68` | Percorre `global->allgcopages` (offset `0x320` na `3222`) chamando o callback `(ctx, page, gco)` para cada objeto GC. |
| `pushlstring` (`lua_pushlstring`) | `0x35f3869` | Cria/interna `TString` e empurra em `L->top`. Mesma checagem de GC no início de `createtable`. |
| `barrierf` (`luaC_barrierf`) | `0x278b558` | Checa bits de cor GC (`marked`) em `o` e `v` e faz `jmp` para `luaC_barrierf_slow` quando objeto preto aponta para branco. |
| `setupvalue` (`lua_setupvalue`) | `0x35f49ee` | Chama `aux_upvalue` (`0x35f4970` na `3222`) e copia `L->top - 0x10` para o upvalue (ou `UpVal->v`), com barreira GC. |
| `bc_decompress` (`decompressbytecode`) | `0x47076d0` | Procura xref da magic `"RSB1"` (zstd + xor + xxhash32). Recebe `(out_ptr, compressed_str)`. |
| `bc_luau_load` (`luau_load`) | `0x2719d32` | Mesmo `luau_load` de `vm::Anchors`. |
| `bc_delete` (`operator delete`) | `0x1e18ce8` | Mesmo `operator delete` de `vm::Anchors` (libera o buffer descomprimido longo). |
| `namecall_direto` (`lua_UserdataDirectNamecall`) | `0x271f198` | Xref em tabelas de `udatadirect` / `Instance`: rotina chamada pelo fast-path `NAMECALLUDATA`. |
| `newlclosure` (`luaF_newLclosure`) | `0x271aae3` | Aloca `0x20 + 16*nelems`, zera `isC`, grava `nupvalues`, `stacksize`, `preload`, `env`, `p`, e inicializa uprefs com `nil`. |

---

## 5. Lista 3 — Estruturas Internas e Onde Encontrar Cada Offset

### A. `lua_State` (`LayoutL` em `crates/luaria/src/engine.rs`)
| Campo | `3222` | Onde encontrar no desmonte |
|---|---|---|
| `status` | `+0x03` | `lua_resume` (`cmpb $0, 3(%rdi)`). |
| `ci` | `+0x08` | `luaD_precall`: `mov rax, [rbx+ci]; add rax, 0x20 (sizeof CallInfo); mov [rbx+ci], rax`. |
| `stack_last` | `+0x10` | `lua_pushnil` / `luaD_precall`: `mov rax, [rdi+stack_last]; sub rax, [rdi+top]`. |
| `global` | `+0x18` | `lua_createtable` / `lua_pushlstring`: `mov rax, [rdi+global]; mov rcx, [rax+...]`. |
| `top` | `+0x20` | `lua_pushnil` / `lua_setmetatable`: ponteiro incrementado em `+0x10` a cada push. |
| `base` | `+0x28` | `lua_setmetatable` / `lua_setupvalue`: `base + (idx-1)*16` no acesso a argumentos positivos. |
| `stack` | `+0x30` | `luaD_reallocstack`: ponteiro base da pilha realocado junto com `ci` e `base_ci`. |
| `nccalls` | `+0x58` | `luaD_call`: `mov eax, [rdi+nccalls]; inc eax; mov [rdi+nccalls], ax; cmp eax, 0xC8`. |
| `namecall` | `+0x60` | `LOP_NAMECALL` na VM (`mov [L+namecall], TString*`) e `Instance::__namecall`. |
| `userdata` (`ExtraSpace`) | `+0x48` (ou `+0x78`) | Função de identidade/capabilities do Roblox (`setthreadidentity`): `mov rax, [L+userdata]`. |

### B. `Closure`, `Proto`, `Table`, `TString`, `Udata`, `CallInfo` e `TValue`
| Estrutura / Campo | `3222` | Onde encontrar |
|---|---|---|
| `TValue.value` | `+0x00` (8 bytes) | Todo acesso a valor no stack. |
| `TValue.tt` (tag) | `+0x0c` (4 bytes) | `lua_pushnil` (`movl $0, 0xc(rax)`), `lua_getmetatable`. |
| **Tags `TValue`** | `nil=0, bool=1, lud=2, num=3, vec=4, str=6, tbl=7, fn=8, ud=9, thr=10` | **Atenção:** `2748` usa `str=5, tbl=6, fn=7, ud=8, thr=9` (sem `vector` ou ordem diferente — sempre conferir em `lua_pushnil`, `lua_createtable`, `lua_pushlstring`, `lua_pushcclosurek`!). |
| `GCheader.tt` | `+0x00` (ou `+0x01` na 2748) | `lua_getmetatable` / `luaC_barrierf`: `mov (%rdi), %al` vs `mov 1(%rdi), %al`. |
| `Closure.isC` | `+0x03` | `luaF_newLclosure` / `lua_pushcclosurek`. |
| `Closure.preload` / `stacksize` / `nupvalues` | `+0x04` / `+0x05` / `+0x06` | `luaF_newLclosure` (note: na `2746/2748` a ordem de `isC/nupvalues/stacksize/preload` mudou!). |
| `Closure.env` | `+0x10` | `luaF_newLclosure` / `getfenv`. |
| `Closure.p` (`Proto*`) / `c.f` | `+0x18` (ou `+0x28` na 2748) | `luaF_newLclosure` (`l.p`) e `lua_pushcclosurek` (`c.f`). |
| `Closure.uprefs` | `+0x20` (ou `+0x30`) | `luaF_newLclosure` (laço que preenche `uprefs` com `nil`). |
| `Table.readonly` | `+0x04` (ou `+0x05` na 2748) | `luaH_set` / erro `"attempt to modify a readonly table"`. |
| `Table.tmcache` | `+0x05` | `LOP_NAMECALL` (`testb $2, tmcache(%rbx)`). |
| `Table.metatable` | `+0x10` / `+0x18` | `lua_getmetatable` / `lua_setmetatable`. |
| `TString.len` / `TString.data` | `+0x14` / `+0x18` | `lua_pushlstring`: lê tamanho (`u32`) e copia string para `data`. |
| `CallInfo.func` / `savedpc` / `top` | `+0x08` / `+0x10` / `+0x18` | `luaD_precall` (`func` e `top` do frame). |
| `ExtraSpace` (`identity`, `caps`) | `id=+0x30`, `caps=+0x48` | `luaria-offsets seguranca "$B"`. **Atenção:** `Caps.tabela` em `caps.rs` é um VA do ELF — sempre somar a `base` em runtime! |

### C. Estruturas do Motor (`ScriptSignal`, `Slot`, `LiveThreadRef`)
| Estrutura / Campo | Como encontrar |
|---|---|
| `ScriptSignal` | `*(Udata + 0x10)`. |
| `SlotList` em `ScriptSignal` | Fazer dump de `*(Udata + 0x10)` antes e depois de `sig:Connect(fn)`: o ponteiro que sai de `0` (ou muda) é o `SlotList*` (`+0x20` na `3222`, `+0x28` na `2748`). |
| `Slot` | Desmontar `ScriptSignal::connect` (`Slot::Slot`): ver onde grava `WeakFunctionRef` (`+0x58` na 2748), `LiveThreadRef*` (`+0x68`), `signal` (`+0x28`) e flag `connected`/`enabled` (`+0x18` bit 2 na 3222, `+0xb4` na 2748). |
| `LiveThreadRef::funcRef` | Em `getconnections`, é o `i32` lido do `LiveThreadRef` (`+0x34` na 3222) e buscado em `getreg()[ref]`. |

---

## 6. Lista 4 — Como Atualizar Cada Função Nativa (`nativas.rs` e `ponte_nativas.rs`)

### Bloco de Memória (`crates/luaria/src/nativas.rs`)
Usa `Layout` / `TROCAS_*` para derivar variantes a partir do bloco base:
- `getrawmetatable` / `setrawmetatable` / `setreadonly`: dependem de `L->base`, `L->top`, `lua_getmetatable`, `lua_setmetatable`, `lua_pushnil`, `Table.readonly`, e tags de `TValue` (`TTABLE`, `TUSERDATA`, `TSTRING`).
- `getconstant` / `getupvalue`: dependem de `L->base`, `L->top`, `Closure` (`isC`, `p`, `uprefs`), `Proto` (`k`, `sizek`) e tags `TFUNCTION`/`TNUMBER`.
- `getgc`: chama `lua_createtable` + `luaM_visitgco`; depende de `L->base`, `L->top`, `GCheader.tt` e tag `TTABLE`.

### Página da Ponte (`crates/luaria/src/ponte_nativas.rs`)
Cada função fica num offset fixo da página RWX (`TAM_PAGINA = 0x4000`):

| Função | Offset na página | O que atualizar na build nova |
|---|---|---|
| `pe` / `pr` | `0x000` / `0x300` | `L->base`, `L->top`, `L->ci`, `ci->top`, tags `TNUMBER`/`TSTRING`/`TBOOLEAN`, slot `lua_pushlstring`. |
| `setconstant` (`n_sk`) | `0x700` | `L->base`, `L->top`, `Closure.p`, `Proto.k`, `Proto.sizek`, `luaC_barrierf`. |
| `setupvalue` (`n_su`) | `0x800` | `L->base`, `L->top`, `Closure.uprefs`, `lua_setupvalue`, `luaC_barrierf`. |
| `getscriptbytecode` / `getscriptclosure` (`gsb`/`gsc`/`prep`) | `0x920` / `0xa00` / `0xb00` | `bc_decompress`, `bc_luau_load`, `bc_delete`, `pushlstring`, e os offsets do container de bytecode no `LocalScript`/`ModuleScript` (ou usar varredura por `"RSB1"` como `CODIGO_PREP_SCAN_2748`). |
| `getnamecallmethod` / `setnamecallmethod` (`n_gnm`) | `0xe20` | `L->base`, `L->top`, `L->namecall`, tag `TSTRING`, `TString.len` (`+0x14`), `TString.data` (`+0x18`). |
| `udclear` (`n_udclear`) | `0xe90` | `L->global`, `L->top`, `L->stack_last`, âncora `lua_UserdataDirectNamecall`, janela em `global_State` (`+0x1800..+0x1c00` na 3222), tag `TFUNCTION` e `Closure.isC`. |
| `hookfunction` / `restorefunction` (`n_hf`/`n_rf`) | `0x168` / `0x260` | `L->base`, `L->top`, `Closure` (`isC`, `preload`, `stacksize`, `nupvalues`, `p`, `uprefs`), `luaF_newLclosure`. |
| `newcclosure` (`n_ncc`) | `0x1000` / `0x1080` | `lua_pushcclosurek`, `lua_pcall`, `luaD_throw`. |
| `gethiddenproperty` (`n_ghp`) | `0x1200` | `find_property_descriptor`, `push_property`, `operator_delete`, `L->base`, `L->top`. |
| `getreg` (`n_getreg`) | `0x1600` | `L->global`, `off_registry` (`vm::resolve_off_registry`), `L->top`. |
| `getproto` (`n_getproto`) | `0x1680` | `Closure.p`, `Proto.p`, `Proto.sizep`, `luaF_newLclosure`. |
| `setscriptable` / `getstack` / `setstack` | `0x1960` / `0x1a80` / `0x1be0` | `L->base`, `L->top`, `L->ci`, `L->base_ci`, `CallInfo.func`, `find_property_descriptor`. |
| `getconnections` / `setslot` | `0x1ca0` / `0x1e28` | `L->base`, `L->top`, tag `TUSERDATA`, `ScriptSignal->SlotList`, `Slot` (`next`, `signal`, `LiveThreadRef`, `connected`). |
| `fireclickdetector` | `0x1e80` | `FireClickDetector` / `FireRightMouseClick` VAs (`nativas.rs`). |
| `setid` (`setthreadidentity`) | `0x2e00` (ext) | `L->userdata` (`ExtraSpace`), `ExtraSpace.identity`, `ExtraSpace.capabilities`, tabela de caps (`Caps.tabela + base`). |

---

## 7. Dicas Críticas para Evitar Bugs e Crashes

1. **Armadilha do `disp8` >= `0x80` no `trocar()`:**
   Em x86-64, `[rbx + 0x80]` em formato curto (`48 8b 43 80`) é interpretado pela CPU como **`[rbx - 0x80]`** (signed `int8`)! Qualquer offset `>= 0x80` (ex.: `L->top = 0x80` na 2748) **exige** `disp32` (`48 8b 83 80 00 00 00`). Nunca faça `trocar` de 1 byte `0x20 -> 0x80` — remonte o blob com `as` + `objcopy` e coloque na região livre (`0x2000..0x4000`) se crescer.
2. **Alinhamento de instruções / saltos relativos:**
   Se trocar uma instrução de 4 bytes por 7 bytes no meio do código, todos os `jmp`/`jcc`/`call [rip+...]` que cruzam aquele ponto ficam com deslocamento errado. Sempre use `as` (`.S`) quando mudar tamanho de instrução.
3. **Relocação ASLR (`base + VA`):**
   Todo VA vindo do ELF (`Perfil`, `Anchors`, `Caps.tabela`, `FIRE_CLICK_VA_*`) precisa ser somado à `base` em runtime antes de gravar em slots da página ou no stub.
4. **Validação antes de testar ao vivo:**
   Os testes unitários (`cargo test -p luaria`) desmontam cada bloco com `iced-x86` e verificam que nenhum salto escapa do bloco e nenhum slot aponta para fora da página. Sempre rode `cargo test -p luaria` antes de injetar no cliente!
5. **Nunca testar offset no chute:**
   Se `luaria-offsets mapa` marcar `CONFLITO` ou `sem prova`, ou se `prologo` não casar 100%, não force: confira no `objdump` do `libroblox.so` novo ou use `LUARIA_PROBE=1` (`probeL`) para ler a estrutura ao vivo antes de escrever na memória.
