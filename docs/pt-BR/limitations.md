# Limitações

English: [limitations.md](../limitations.md)

O que não funciona, funciona só em parte, ou depende de trabalho que ainda não foi feito. Medido por payload: o motor só conhece o binário do cliente em que foi validado, e o resto da lista vale para esse build.

## Estrutural

- **Payload fixo.** O motor valida os pontos de entrada antes de usá-los. Se a Roblox atualizar o cliente, o motor falha alto com mensagem em vez de executar código errado. Cada atualização exige nova medição.
- **Plataforma.** Só Linux com o cliente Android x86_64 no Mocktail. Não há suporte a Windows, macOS, iOS ou ao cliente desktop.
- **Scripts longos travam o jogo.** A chamada remota segura todas as threads até voltar. Abortar no meio não é seguro: o `luaD_call` foi tomado no meio da pilha do jogo e um retorno forçado corrompe o estado. Scripts devem ser curtos.
- **Thread principal.** O motor recusa a `Main`, porque a chamada remota segura o render enquanto espera. Ele espera uma thread de script (`RBX Worker`).
- **Sem `pcall` do lado C por padrão.** Erro de script sobe pelo `luaD_call` do jogo. `LUARIA_WRAP=1` embrulha em `pcall`.
- **A capability vem de uma identidade elevada.** A thread capturada começa com menos permissões que a principal. `LUARIA_IDENTIDADE` (padrão `8`) grava a identidade e a máscara de capabilities direto na corrotina que executa o chunk, antes da primeira linha do código do usuário; a mesma identidade é herdada por callbacks agendados com `task.delay`. `Instance.new`, `GetService("Players")`, `LocalPlayer`, `CurrentCamera` e `httpGet` passam a funcionar no script e dentro desses callbacks. Não é a identidade da thread principal: serviços que o cliente protege nesse nível (por exemplo `CoreGui`) continuam devolvendo `nil`. `LUARIA_IDENTIDADE=0` mantém o chunk no sandbox.
- **As nativas seguem o payload.** Endereços e layouts são medidos por payload e guardados como perfis (20836 e 3222). O motor escolhe o perfil casando os prólogos vivos de `lua_setmetatable`/`lua_pushnil` e recusa o bloco quando nenhum serve. A nativa cuja ABI não foi derivada para o payload escolhido é publicada como `nil` em vez de apontar para uma rotina errada. No payload 3222 todas as rotinas nativas estão ligadas e validadas ao vivo: `getrawmetatable`, `setreadonly`, `setrawmetatable`, `getconstant`, `getupvalue`, `debug.setupvalue`, `getscriptbytecode`, `getscriptclosure`, `getgc` (e as APIs construídas em cima dela, como `getnilinstances`, `getsenv`, `getrunningscripts` e `getloadedmodules`) e as nativas da ponte com o host. O layout do GC do 3222 foi medido ao vivo (`tt` em +0, `marked` em +1, máscara do coletor em `global+0`, `Table.array` em +0x18) e a varredura usa o callback do visitor do próprio payload. As nativas de bytecode leem o container do objeto do script (`obj+0x118` para ModuleScript, `obj+0x170` para LocalScript), decifram (`"RSB1"` + tamanho + zstd) e chamam o descompressor e o `luau_load` do próprio cliente; script sem container carregado devolve `nil`. Ficam desligadas no 20836 e em qualquer payload sem os prólogos medidos do descompressor/carregador.
- **Chunk grande.** Chunks de `0x118` bytes ou mais passam pela verificação de assinatura do Roblox e seriam recusados. O motor troca o compare dentro do carregador por um valor que o verificador nunca devolve; é um patch de um byte, idempotente, aplicado só quando o chunk chega a esse tamanho. Chunks menores não passam pela verificação.
- **Retry.** Se a thread parada estiver num estado que o carregador não aceita, a tentativa falha e o motor tenta de novo, até 3 vezes.

## Diferenças de comportamento

- **`loadstring` dinâmico é lento.** O interpretador em Luau roda cerca de 10 vezes mais devagar que o nativo em laços e chamadas. `loadstring` com literal é compilado pelo host e roda no nativo.
- **`HttpGet` com URL de tempo de execução.** Um `game:HttpGet("...")` literal é baixado e inlinado pelo host antes de compilar. Qualquer outro argumento (variável, concatenação, ou literal cujo download falhou) vira a global `HttpGet`, que busca pelo canal `request` enquanto o script roda. O cliente não tem `game.HttpGet` próprio.
- **Erros nativos sem linha.** Erro de `error`/`assert` mostra `nome:linha`; erro nativo (indexar nil, aritmética em nil) aponta para o interpretador, sem a linha do script.
- **Recursão não-tail** estoura em cerca de 3500 níveis (o nativo chega a cerca de 20000). Tail call é constante.
- **Números de linha** de erro só batem antes da primeira reescrita de `loadstring` inlinado.
- **Escrita em arquivo** só chega ao disco com a UI aberta: é a UI que lê o log do cliente e aplica as escritas. `luaria-cli` sozinho não grava. Arquivos acima de 4 MB ficam só na memória da sessão (legíveis e acrescentáveis na mesma execução), porque transportá-los como linhas de log custaria dezenas de milhares de prints.
- **`request`** morre com `host not responding (open the UI)` se nem a UI nem `luaria-cli --ficar` estiverem rodando.
- **`getsenv`** falha em alguns scripts do UNC ("script has no environment"): o ambiente já foi coletado do GC.

## Aproximadas

Estas funções existem e cobrem casos comuns, mas não reproduzem o comportamento real em tudo:

- `Drawing`: Frame, TextLabel e ImageLabel viram objetos numa ScreenGui. Triangle e Quad preenchidos saem só com contorno.
- `newcclosure`: closure via `coroutine.wrap`. Erro dentro mata a closure; sem recursão nem yield.
- `getrunningscripts`, `getloadedmodules`: heurística. Encontram envs de script pelo GC; uma tabela de usuário com campo `script` também conta. `getloadedmodules` lista módulo com env vivo, não o histórico de `require`.
- `getinstances`, `getscripts`, `getnilinstances`: árvore do DataModel e instâncias sem pai vindas do GC.
- `gethiddenproperty`: lê a propriedade nativamente via `PropertyDescriptor` (incluindo `Color3uint8`, `BinaryString`, `SharedString`, `NetAssetRef`, `AssetContentMap`, `Enum` e tipos padrão), com fallback para `UGCValidationService:GetPropertyValue` quando necessário. `sethiddenproperty` e `setscriptable` também estão implementadas nativamente no payload 3222.
- `compareinstances`: compara as Instances direto (`cloneref` já devolve a Instance real, não um proxy).
- `checkcaller` sempre devolve `true`.
- `getthreadidentity`/`setthreadidentity` guardam um número; não mudam a capability real da thread.
- `hookmetamethod` em userdata (só `__namecall`, payload 3222) tem três diferenças visíveis: o valor devolvido no lugar do original é um embrulho Lua, então `iscclosure` diz `false` e ele não é `==` ao metamétodo real; a primeira chamada desliga o fast-path de namecall direto daquela tag de userdata e a VM remenda o callsite para o caminho lento (o remendo é permanente, então quem desfaz o hook é a restauração da metatable); e só o `namecalltm` do cache da tag é zerado, nunca o trampolim C. `hookmetamethod` em tabela não muda.
- `getnamecallmethod` só devolve método dentro de um hook de `__namecall` instalado pelo executor (um contador Lua acompanha o aninhamento). Fora dele devolve `nil`: o cliente nunca limpa `lua_State.namecall` quando o namecall retorna, então o campo sozinho reportaria um método velho.
- **`fireproximityprompt` pode derrubar o cliente.** É implementada em Lua com `ProximityPrompt:InputHoldBegin()`. No payload 3222 o teste da sUNC que chama isso num `Part`/`ProximityPrompt` novos derrubou o cliente dentro da VM; o mesmo lote termina com esse teste pulado. Trate como inseguro até a chamada ser medida a partir de uma thread normal do jogo.
- `debug.getconstant(s)`: a tabela de constantes sai com `-O0`. O teste da UNC espera o `-O1`, e voltar para `-O1` quebra a VM (FASTCALL). Por isso as duas falham no UNC.

## Pendentes de código nativo

Precisam de um stub novo escrito à mão e validado ao vivo, uma função por vez:

`replicatesignal`, `getcallbackvalue`, `getcustomasset`.

Implementadas nativamente no payload 3222 (validação contínua ao vivo nos jogos): `hookfunction`, `restorefunction`, `filtergc`, `getconnections`, `firesignal`, `fireclickdetector`, `firetouchinterest`, `getscripthash`, `debug.getproto(s)`, `debug.getstack`, `debug.setstack`, `sethiddenproperty`, `setscriptable`, `getclipboard`, `setclipboard`.

O `decompile` é implementado em cima do `getscriptbytecode`: manda o bytecode para o `web-server` do Tovek (`http://127.0.0.1:3000/decompile`, trocável com `LUARIA_DECOMPILADOR`) e devolve o Luau. O host libera exatamente essa URL no loopback, com `--noproxy`; os outros endereços locais continuam bloqueados. Sem o servidor no ar o `decompile` dá erro, e o limite de resposta do `request` (768 KiB) vale para o texto decompilado.

## Canal host→jogo

`WebSocket` e `queue_on_teleport` estão implementadas via ponte do host. `rconsole*` e `messagebox` continuam pendentes.

## Não planejado

- Anti-cheat bypass. Ver [legal-notice.md](legal-notice.md).

## Experimental

`debug.setconstant` e `debug.setupvalue` existem como nativas com barreira do GC. `setconstant`, `setupvalue`, `getconstant` e `getupvalue` foram validadas ao vivo no payload 3222: a constante volta na leitura, o `setupvalue` troca o upvalue capturado, e os caminhos de tabela congelada/`setrawmetatable` mexem nos flags do próprio motor. O `setconstant` exige que a constante nova tenha o mesmo tipo da antiga e dá erro caso contrário.
