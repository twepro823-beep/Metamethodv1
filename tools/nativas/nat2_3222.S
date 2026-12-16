# Nativas extras do 3222, na página da ponte (a página do stub e o bloco de
# nativas já estão cheios). Ficam no vão livre entre o nome do chunk
# (0xe00..0xe13) e os slots do fim da página (0xfd8).
#
# Layout medido ao vivo (2026-11-15, leitura de /proc/<pid>/mem com o cliente
# parado no hook; os mesmos valores nos estados do LuaApp e do jogo):
#   lua_State: namecall +0x60 (TString*), top +0x20, stack_last +0x10, global +0x18
#   Closure:   isC +3, preload +4, stacksize +5, nupvalues +6, env +0x10,
#              p +0x18, uprefs +0x20 (medido em luaF_newLclosure e aux_upvalue;
#              o 20836 reordena os bytes para isC +5, nup +4, preload +3, stack +6)
#   global:    bloco lua_UdataDirectAccessData da tag Instance em +0x19b8:
#                +0x00 indextm, +0x10 newindextm, +0x20 namecalltm (TValues)
#                +0x30 index,   +0x38 newindex,   +0x40 namecall (ponteiros)
#   Quando o namecallsite cai no fast-path do motor, ele usa o `namecall`
#   gravado ali e ignora a metatable; com `namecalltm` nulo o fast-path falha, o
#   motor remenda a instrução para LOP_NAMECALL e passa a honrar a metatable.
#   `L->namecall` NÃO é limpo ao fim do namecall (upstream só o zera em
#   lua_newstate), por isso quem decide se existe namecall em curso é o contador
#   do wrapper Lua, não o campo.
#
# A limpeza usa a âncora mais forte possível: o endereço da própria função
# `namecall` do jogo (validada por prólogo antes de virar slot). Sem esse valor
# no slot, a rotina não escreve nada.
    .text

# ---------------------------------------------------------------------------
# hookfunction Lua->Lua (payload 3222)
#
# `n_hf(L)` recebe (alvo, despachante, env) e devolve um clone do alvo. O
# despachante é uma closure Lua SEM upvalues cujo Proto só faz
# `return __luaria_hook(...)`: copiar o corpo dele para o alvo não estoura a
# alocação do alvo (0 upvalues cabem em qualquer Closure) e a chamada do
# gancho passa a ser uma chamada Lua normal (yield/erro funcionam). O gancho
# fica na TABELA `env`, não em upvalue: o Proto é único, o ambiente é por
# closure.
# ---------------------------------------------------------------------------
    .globl n_hf
    .org 0x168
n_hf:
    push %rbp
    mov %rsp,%rbp
    push %r15
    push %r14
    push %r13
    push %r12
    push %rbx
    sub $8,%rsp                  # alinha para o call
    mov %rdi,%rbx                # L
    mov 0x28(%rbx),%r12          # base (3222)
    mov (%r12),%r13              # alvo
    mov 0x10(%r12),%r14          # despachante
    mov 0x20(%r12),%r15          # env (tabela do gancho)
    cmpb $8,0xc(%r12)            # alvo é função?
    jne 9f
    cmpb $8,0x1c(%r12)           # despachante é função?
    jne 9f
    cmpb $0,3(%r13)              # alvo é closure Lua?
    jne 9f
    cmpb $0,3(%r14)              # despachante é closure Lua?
    jne 9f
    cmpb $0,6(%r14)              # nupvalues == 0? (+6 no 3222)
    jne 9f
    # orig = luaF_newLclosure(L, alvo->nupvalues, alvo->env, alvo->l.p)
    mov %rbx,%rdi
    movzbl 6(%r13),%esi          # nelems = alvo->nupvalues (+6)
    mov 0x10(%r13),%rdx
    mov 0x18(%r13),%rcx
    call *slot_nl(%rip)
    # copia os uprefs do alvo para o clone
    movzbl 6(%r13),%ecx          # nupvalues (+6)
    test %ecx,%ecx
    je 2f
    xor %edx,%edx
1:
    movups 0x20(%r13,%rdx),%xmm0
    movups %xmm0,0x20(%rax,%rdx)
    add $16,%rdx
    dec %ecx
    jne 1b
2:
    # publica o clone em base[0]: fica enraizado na pilha antes de mexer no alvo
    mov %rax,(%r12)
    movq $0,8(%r12)
    movb $8,0xc(%r12)
    lea 0x10(%r12),%rcx
    mov %rcx,0x20(%rbx)          # top = base + 1
    # o alvo assume o corpo do despachante (0 upvalues)
    movb $0,3(%r13)
    movzbl 4(%r14),%ecx          # preload (+4)
    movb %cl,4(%r13)
    movzbl 5(%r14),%ecx
    movb %cl,5(%r13)
    movzbl 6(%r14),%ecx
    movb %cl,6(%r13)
    mov %r15,0x10(%r13)          # env = tabela do gancho
    mov 0x18(%r14),%rcx
    mov %rcx,0x18(%r13)          # p = Proto do despachante
    mov $1,%eax
    jmp 10f
9:
    xor %eax,%eax
10:
    add $8,%rsp
    pop %rbx
    pop %r12
    pop %r13
    pop %r14
    pop %r15
    pop %rbp
    ret

# `n_rf(L)` recebe (alvo, original) e devolve o corpo do original ao alvo,
# inclusive o ambiente. O original é sempre um clone feito por `n_hf`, então
# o número de uprefs cabe na alocação do alvo (é o mesmo do alvo antes do hook).
# Sem resultado no sucesso; devolve `true` quando recusa (layout inesperado),
# para o prelude transformar em erro em vez de fingir que restaurou.
    .globl n_rf
    .org 0x260
n_rf:
    push %rbp
    mov %rsp,%rbp
    push %r14
    push %r13
    push %r12
    push %rbx
    sub $8,%rsp
    mov %rdi,%rbx
    mov 0x28(%rbx),%r12
    mov (%r12),%r13              # alvo
    mov 0x10(%r12),%r14          # original
    cmpb $8,0xc(%r12)
    jne 9f
    cmpb $8,0x1c(%r12)
    jne 9f
    cmpb $0,3(%r14)              # original é closure Lua?
    jne 9f
    movb $0,3(%r13)
    movzbl 4(%r14),%ecx
    movb %cl,4(%r13)
    movzbl 5(%r14),%ecx
    movb %cl,5(%r13)
    movzbl 6(%r14),%ecx
    movb %cl,6(%r13)
    mov 0x10(%r14),%rcx
    mov %rcx,0x10(%r13)          # env
    mov 0x18(%r14),%rcx
    mov %rcx,0x18(%r13)          # p
    movzbl 6(%r14),%ecx          # nupvalues (+6)
    test %ecx,%ecx
    je 8f
    xor %edx,%edx
1:
    movups 0x20(%r14,%rdx),%xmm0
    movups %xmm0,0x20(%r13,%rdx)
    add $16,%rdx
    dec %ecx
    jne 1b
8:
    xor %eax,%eax                # sucesso: nenhum resultado
    jmp 10f
9:
    mov $1,%eax                  # falha: devolve true para o prelude errar
10:
    add $8,%rsp
    pop %rbx
    pop %r12
    pop %r13
    pop %r14
    pop %rbp
    ret

# int n_gnm(lua_State* L [, string metodo]): sem argumento, empilha o nome do
# namecall em curso (0 resultados se L->namecall não parece TString curta).
# Com um argumento string, apenas restaura L->namecall com aquela TString e
# devolve 0 resultados — é o que fecha o buraco de um namecall aninhado dentro
# do hook trocar o campo antes de o hook chamar o original.
    .globl n_gnm
    .org 0xe20
n_gnm:
    push %rbp
    mov %rsp,%rbp
    push %rbx
    push %r12
    mov %rdi,%rbx
    mov 0x28(%rbx),%rax          # base = primeiro argumento
    mov 0x20(%rbx),%rcx          # top
    sub %rax,%rcx
    cmp $0x10,%rcx
    jb 4f
    cmpb $6,0xc(%rax)            # argumento é string?
    jne 4f
    mov (%rax),%rdx              # TString*
    mov %rdx,0x60(%rbx)          # L->namecall = argumento
    xor %eax,%eax
    jmp 3f
4:
    mov 0x60(%rbx),%r12          # L->namecall
    test %r12,%r12
    je 2f
    cmpb $6,(%r12)               # tt == LUA_TSTRING
    jne 2f
    mov 0x14(%r12),%edx          # len
    cmp $256,%edx
    jae 2f
    lea 0x18(%r12),%rsi          # data
    mov %rbx,%rdi
    call *slot_pl(%rip)
    mov $1,%eax
    jmp 3f
2:
    xor %eax,%eax
3:
    pop %r12
    pop %rbx
    pop %rbp
    ret

# int n_udclear(lua_State* L): anula o namecalltm do cache de acesso direto.
# Devolve booleano (1 = limpou). Sem o slot da âncora, devolve falso sem escrever.
    .globl n_udclear
    .org 0xe90
n_udclear:
    push %rbp
    mov %rsp,%rbp
    push %rbx
    push %r12
    mov %rdi,%rbx
    xor %edx,%edx                # limpou = 0
    mov 0x18(%rbx),%r8           # global
    test %r8,%r8
    je 8f
    mov slot_nc(%rip),%r12       # âncora: namecall do jogo
    test %r12,%r12
    je 8f
    lea 0x1800(%r8),%r9          # janela do array udatadirect
    lea 0x1c00(%r8),%r10
1:
    mov (%r9),%rax
    cmp %r12,%rax
    jne 5f
    lea -0x20(%r9),%rcx          # &namecalltm
    cmpl $0,0xc(%rcx)            # já nil? fast-path desligado
    je 6f
    mov (%rcx),%rax
    test %rax,%rax
    je 5f
    cmpb $8,(%rax)               # closure
    jne 5f
    cmpb $1,0x3(%rax)            # closure C
    jne 5f
    movl $0,0xc(%rcx)            # tt = LUA_TNIL
6:
    mov $1,%edx
5:
    add $8,%r9
    cmp %r10,%r9
    jb 1b
8:
    # empilha o booleano, mas só com espaço na pilha (senão devolve 0 resultados)
    mov 0x20(%rbx),%rax          # top
    lea 0x10(%rax),%rcx
    cmp 0x10(%rbx),%rcx          # stack_last
    ja 9f
    mov %edx,(%rax)              # booleano
    movb $1,0xc(%rax)
    addq $0x10,0x20(%rbx)
    mov $1,%eax
    jmp 7f
9:
    xor %eax,%eax
7:
    pop %r12
    pop %rbx
    pop %rbp
    ret

# Endereço de `lua_UserdataDirectNamecall` do jogo (base + VA), gravado pelo host.
# Endereço de `luaF_newLclosure` do payload, gravado pelo host.
    .org 0xf20
slot_nl:
    .quad 0

    .org 0xfe8
slot_nc:
    .quad 0
# lua_pushlstring(L, data, len) — slot compartilhado com o resto da página.
    .org 0xff0
slot_pl:
    .quad 0
