# Fonte do blob `CODIGO_GETUPVALUE_3222` em crates/luaria/src/nativas.rs.
# Montar e colar os bytes (o array é conferido pelos testes de desmontagem):
#   gcc -c getupvalue3222.S -o gu.o
#   objcopy -O binary --only-section=.text gu.o getupvalue3222.bin
#   xxd -p getupvalue3222.bin
.intel_syntax noprefix
.text
.globl getupvalue3222
# n_gu(f, i) -> empilha o i-ésimo upvalue da closure e devolve 1, ou 0.
# Espelha aux_upvalue (0x35f4970) deste payload: contagem em p->nups (+3) para
# closures Lua e em Closure+6 para C; uprefs Lua em +0x20, C em +0x30; upref com
# tag LUA_TUPVAL (0x10) é um ponteiro para UpVal (->v em +8), senão o próprio
# TValue já é o valor (upvalue fechado/inline, como o 20836 já tratava).
getupvalue3222:
    mov rsi, [rdi+0x28]        # base
    mov rax, [rdi+0x20]        # top
    mov rdx, rax
    sub rdx, rsi
    cmp rdx, 0x20              # (f, i)
    jl  fail
    cmp dword ptr [rsi+0x0c], 8
    jne fail
    mov rcx, [rsi]             # Closure*
    test rcx, rcx
    je  fail
    cmp dword ptr [rsi+0x1c], 3
    jne fail
    movsd xmm0, [rsi+0x10]
    cvttsd2si r10, xmm0
    sub r10, 1
    cmp byte ptr [rcx+3], 0    # isC
    jne c_closure
    mov r11, [rcx+0x18]        # l.p
    test r11, r11
    je  fail
    movzx r8d, byte ptr [r11+3]  # p->nups
    lea rdx, [rcx+0x20]        # l.uprefs
    jmp check
c_closure:
    movzx r8d, byte ptr [rcx+6]  # c.nupvalues
    lea rdx, [rcx+0x30]        # c.upvals
check:
    cmp r10, r8
    jae fail
    shl r10, 4
    add rdx, r10               # &uprefs[i-1]
    cmp dword ptr [rdx+0x0c], 0x10
    jne inline_value
    mov rdx, [rdx]             # UpVal*
    test rdx, rdx
    je  fail
    mov rdx, [rdx+8]           # UpVal->v (valor no stack ou fechado)
inline_value:
    lea r11, [rax+0x10]
    cmp r11, [rdi+0x10]        # stack_last
    ja  fail
    mov rcx, [rdx]
    mov r8, [rdx+8]
    mov [rax], rcx
    mov [rax+8], r8
    add qword ptr [rdi+0x20], 0x10
    mov eax, 1
    ret
fail:
    xor eax, eax
    ret
