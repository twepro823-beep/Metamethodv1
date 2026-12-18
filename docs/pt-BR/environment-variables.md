# Variáveis de ambiente

English: [environment-variables.md](../environment-variables.md)

Todas as variáveis lidas pelo código. Nenhuma é obrigatória.

## Uso

| Variável | Padrão | Efeito |
| --- | --- | --- |
| `LUARIA_LOG` | log mais recente entre `/tmp/luaria-client.log` e o log interno do Mocktail | Log do cliente que a UI e `tools/unc.sh` acompanham |
| `LUARIA_SCRIPTS` | `~/.local/share/luaria/scripts` | Pasta da aba Scripts |
| `LUARIA_CHANGELOG` | `CHANGELOG.md` no diretório atual | Arquivo lido pela Home. Sem ele, a Home mostra o estado vazio |
| `LUARIA_IDENTIDADE` | `8` | Identidade devolvida por `getthreadidentity` no prelude. `0` mantém o padrão do prelude (`2`). Não muda a capability real da thread |
| `LUARIA_NATIVAS` | ligado | `0` desliga as nativas (`getrawmetatable`, `setreadonly`, `getgc`...) |
| `LUARIA_WRAP` | desligado | `1` embrulha o script em `pcall`. Erro vira retorno booleano |
| `LUARIA_PERMITIR_MAIN` | desligado | `1` aceita a thread `Main` na chamada remota. Congela o render; só para teste |
| `LUARIA_EST` | `1` | Estratégia de chamada remota |
| `LUARIA_LUAU_O` | `0` | Nível `-O` do compilador. Acima de 0 emite FASTCALL e a VM do cliente executa o builtin errado |
| `LUARIA_FFLAGS` | flags de compilação fixas do motor | Substitui as flags passadas ao compilador |
| `LUARIA_LUAU_COMPILE` | `~/.cache/luaria/luau-compile` | Caminho do `luau-compile` |
| `LUARIA_DECOMPILADOR` | `http://127.0.0.1:3000/decompile` | URL para onde o `decompile` manda o bytecode (o `web-server` do Tovek). O host libera exatamente essa URL no loopback; os outros endereços locais continuam bloqueados |
| `LUARIA_CANTOS` | ligado | `0` usa janela retangular e opaca (para compositor sem suporte a transparência) |
| `LUARIA_DEV` | desligado | `1` lê `assets/ui/` do disco, a partir do diretório atual |
| `LUARIA_VISTA`, `LUARIA_ARQUIVO` | vazio | Abrem a UI direto numa vista ou arquivo (uso de desenvolvimento) |

## Diagnóstico

| Variável | Efeito |
| --- | --- |
| `LUARIA_DIAG` | Log detalhado: registradores, campos do `Proto`, pilha e bytes de código |
| `LUARIA_VERBOSE` | Log extra da sonda de estado |
| `LUARIA_SEM_REMAP` | Manda o chunk compilado sem traduzir os opcodes (diagnóstico) |
| `LUARIA_SEM_EXEC` | Para depois da carga, sem chamar a closure |
| `LUARIA_SEM_PRELUDE` | Executa sem o prelude |
| `LUARIA_PROBE` | Para depois da sonda de estado |
| `LUARIA_REJEITAR_VM` | Diagnóstico da separação das tabelas globais entre app e jogo |
| `LUARIA_FREIO` | Endereço (hex) do ponto de chamada usado no lugar do descoberto. Só para depurar o motor |
| `LUARIA_VIOLACOES` | Mostra sempre a linha dos bits de segurança (`violations: antes=… load=… fim=…`), mesmo limpo |
| `LUARIA_RESTAURAR_VIOLACOES` | Ligado; `0` desliga a restauração read-modify-write dos bits de segurança depois do load e da chamada |
| `LUARIA_REGISTRY_FREE` | Offset (hex) de `registryfree` no `global_State`, para build ainda não medida |
| `LUARIA_MONITOR` | Ligado; `0` desliga o monitor contínuo dos bits de segurança que amostra enquanto o chunk roda |
| `LUARIA_MONITOR_MS` | Intervalo de amostragem do monitor em milissegundos (padrão `5`) |
| `LUARIA_MONITOR_CAUDA_MS` | Quanto o monitor continua amostrando depois que a chamada remota retorna (padrão `2000`): o corpo do script é agendado com `task.defer` e roda depois dela |
| `LUARIA_LIMPAR_VIOLACOES` | Ligado; `0` desliga a limpeza final que re-liga todo bit de segurança apagado depois da execução (threads paradas, índice do registry preservado) |
| `LUARIA_DESARMAR_SEGURANCA` | Ligado; `0` desliga o NOP nos sites do payload que apagam os bits de segurança, mantendo os bits de pé durante toda a execução |

Marcadores de log do tipo `LUARIA_FS`, `LUARIA_CLIP`, `LUARIA_ERRO` e `LUARIA_PLAYER` são linhas que o script imprime para a UI, não variáveis de ambiente.
