# getgc do 3222: duas passadas pelo luaM_visitgco. A primeira conta os objetos
# vivos (função, userdata e, com includeTables, tabela); a segunda escreve os
# TValues direto no array da tabela resultado criada no meio.
#
# Layout medido neste payload (2026-11-15, sonda ao vivo):
#   lua_State: top +0x20, base +0x28, global +0x18
#   GCObject:  tt +0, marked +1, memcat +2   (CommonHeader moderno: tt/marked/memcat)
#   global:    currentwhite +0 (máscara = currentwhite ^ 3)
#   LuaTable:  sizearray +8, node +0x10, array +0x18
# Os slots de lua_createtable/luaM_visitgco ficam em 0x210/0x218 (o bloco do
# 3222 usa 0x220 em diante porque a getupvalue termina em 0x20d).
    .text
    .org 0x210
slot_create:
    .quad 0
slot_visit:
    .quad 0

    .globl getgc3222
    .org 0x220
getgc3222:
    push %rbp
    mov %rsp,%rbp
    push %rbx
    sub $0x48,%rsp
    mov %rdi,%rbx
    xor %ecx,%ecx
    mov 0x20(%rbx),%rax        # top
    sub 0x28(%rbx),%rax        # - base
    cmp $0x10,%rax
    jl 1f
    mov 0x28(%rbx),%rsi        # base
    cmpl $0x1,0xc(%rsi)        # primeiro TValue é booleano?
    jne 1f
    movzbl (%rsi),%ecx
1:
    mov %rcx,0x8(%rsp)         # ctx.includeTables
    mov 0x18(%rbx),%rax        # global_State*
    movzbl (%rax),%eax         # currentwhite
    xor $0x3,%eax              # otherwhite (bits brancos)
    mov %rax,(%rsp)            # ctx.mask
    movq $0,0x10(%rsp)         # ctx.count = 0
    movq $0,0x38(%rsp)         # ctx.segunda = 0
    mov %rbx,%rdi
    mov %rsp,%rsi
    lea cb(%rip),%rdx
    call *slot_visit(%rip)     # luaM_visitgco(L, &ctx, cb)
    mov %rbx,%rdi
    mov 0x10(%rsp),%rsi        # narray = contagem
    xor %edx,%edx
    call *slot_create(%rip)    # lua_createtable(L, count, 0)
    mov 0x20(%rbx),%rax        # top
    mov -0x10(%rax),%rcx       # tabela resultado (topo)
    mov %rcx,0x30(%rsp)        # ctx.tabela
    mov 0x18(%rcx),%rdx        # Table.array
    mov %rdx,0x28(%rsp)
    mov 0x10(%rsp),%rdx        # capacidade = contagem
    mov %rdx,0x20(%rsp)
    movq $0,0x18(%rsp)         # índice
    movq $1,0x38(%rsp)         # segunda passada
    mov %rbx,%rdi
    mov %rsp,%rsi
    lea cb(%rip),%rdx
    call *slot_visit(%rip)
    mov $1,%eax
    add $0x48,%rsp
    pop %rbx
    pop %rbp
    ret

cb:
    movzbl (%rdx),%eax         # tt
    cmp $0x8,%eax
    je 2f
    cmp $0x9,%eax
    je 2f
    cmp $0x7,%eax
    jne 9f
    cmpq $0,0x8(%rdi)          # includeTables
    je 9f
2:
    movzbl 0x1(%rdx),%eax      # marked
    xor $0x3,%eax
    and (%rdi),%eax            # otherwhite
    test %eax,%eax
    je 9f                      # morto
    cmp 0x30(%rdi),%rdx        # não devolver a própria tabela resultado
    je 9f
    cmpq $0,0x38(%rdi)
    jne 3f
    incq 0x10(%rdi)            # passada 1: conta
    jmp 9f
3:
    mov 0x18(%rdi),%rax        # índice
    cmp 0x20(%rdi),%rax
    jae 9f
    mov %rax,%rcx
    shl $4,%rcx
    add 0x28(%rdi),%rcx        # &array[i]
    mov %rdx,(%rcx)            # valor = GCObject*
    movq $0,0x8(%rcx)
    movzbl (%rdx),%eax
    mov %eax,0xc(%rcx)         # tag do TValue
    incq 0x18(%rdi)
9:
    xor %eax,%eax
    ret
