# Fonte do blob `CODIGO_BC` em crates/luaria/src/ponte_nativas.rs.
# Montar e colar os bytes (os testes conferem saltos, chamadas e slots):
#   gcc -c ponte_bc.S -o bc.o
#   objcopy -O binary --only-section=.text bc.o bc.bin
#   xxd -p bc.bin
#
# `n_gsb` (getscriptbytecode) e `n_gsc` (getscriptclosure) na página RWX da
# ponte, a partir de 0x900. Os quatro slots de endereço ficam no começo do blob
# (0x900..0x920) e o host os preenche; o código começa em 0x920. O blob é
# escrito na orientação do perfil 20836 (`base` em L+0x20, `top` em L+0x28);
# `nativas::trocar` gera a variante 3222 trocando só esses imediatos (base passa
# a L+0x28 e top a L+0x20).
#
# Container: o motor guarda o bytecode num EngineString (24 bytes) dentro de um
# holder apontado pelo campo do script. ModuleScript usa `obj+0x118`; LocalScript
# usa `obj+0x170` (mesma diferença de 0x58 do 2.739). O holder+0x18 é o
# EngineString: long form quando o bit 0 do primeiro byte está ligado (tamanho
# em +0x8, dados em +0x10); short form com tamanho em byte0>>1 e dados em +0x19
# (capacidade 22 bytes, como em `std::string::__init` do motor).
#
# Formato do container (medido no payload 3222): o primeiro bloco é cifrado.
# A semente vem dos 4 primeiros bytes: seed[i] = (raw[i] ^ "RSB1"[i]) + c2[i],
# com c2 = 00 d7 ae 85. A chave é key[i] = seed[i%4] + 0x29*i e o texto claro é
# raw[i] ^ key[i]. O resultado é "RSB1" + tamanho (u32) + frame zstd no +8.
# `decompress` (0x47076d0) confere o checksum e descomprime. A saída é um
# EngineString; quando longa, os dados são liberados com o `operator delete` do
# motor (0x1e18ce8).
#
# Nada aqui chama o motor antes de validar: ponteiro canônico de heap
# (0x550000000000..0x7fffffffffff, alinhado a 8), `[obj+8] == obj` (invariante de
# Instance), EngineString plausível e conteúdo que decifra para "RSB1" + zstd.
# O valor bogus de LocalScript recém-criado (0x10100000000) cai fora da faixa e
# vira `nil`, sem desreferência. O short form é limitado a 22 bytes: um
# "tamanho" maior que isso é campo de outra estrutura, e passá-lo ao
# descompressor estouraria o buffer inline dele na pilha.

.intel_syntax noprefix
.text

# Slots preenchidos pelo host (endereço de cada função do jogo), no começo do blob.
.org 0x00
slot_decompress:
    .quad 0
slot_luau_load:
    .quad 0
slot_delete:
    .quad 0
slot_pushlstring:
    .quad 0

# ---------------------------------------------------------------- n_gsb(L)
.org 0x20
n_gsb:
    push rbp
    mov rbp, rsp
    push rbx
    sub rsp, 0x28
    mov rbx, rdi                # L
    lea rsi, [rsp]              # DecompressResult local
    call prep
    test eax, eax
    jz gsb_nil

    movzx eax, byte ptr [rsp]   # cabeçalho do EngineString devolvido
    test al, 1
    jnz gsb_long
    mov edx, eax                # short: tamanho no byte 0
    shr edx, 1
    lea rsi, [rsp+1]
    jmp gsb_push
gsb_long:
    mov rdx, [rsp+8]
    mov rsi, [rsp+0x10]
gsb_push:
    mov rdi, rbx
    call qword ptr [rip+slot_pushlstring]
    test byte ptr [rsp], 1      # só o formato longo aloca
    jz gsb_done
    mov rdi, [rsp+0x10]
    call qword ptr [rip+slot_delete]
gsb_done:
    mov eax, 1
    jmp gsb_out
gsb_nil:
    mov rax, [rbx+0x28]         # top (perfil 20836)
    mov qword ptr [rax], 0
    mov dword ptr [rax+0x0c], 0
    add qword ptr [rbx+0x28], 0x10
    mov eax, 1
gsb_out:
    add rsp, 0x28
    pop rbx
    pop rbp
    ret

# ---------------------------------------------------------------- n_gsc(L)
.org 0x100
n_gsc:
    push rbp
    mov rbp, rsp
    push rbx
    push r12
    sub rsp, 0x30
    mov rbx, rdi
    mov r12, [rbx+0x28]         # top antes do load
    mov rsi, rsp
    mov rdi, rbx
    call prep
    test eax, eax
    jz gsc_nil

    movzx eax, byte ptr [rsp]
    test al, 1
    jnz gsc_long
    mov ecx, eax
    shr ecx, 1
    lea rdx, [rsp+1]
    jmp gsc_load
gsc_long:
    mov rcx, [rsp+8]
    mov rdx, [rsp+0x10]
gsc_load:
    mov rdi, rbx                # L
    lea rsi, [rip+chunkname]
    xor r8d, r8d                # env = 0 (igual ao loader do motor)
    call qword ptr [rip+slot_luau_load]
    mov dword ptr [rsp+0x20], eax

    test byte ptr [rsp], 1
    jz gsc_checked
    mov rdi, [rsp+0x10]
    call qword ptr [rip+slot_delete]
gsc_checked:
    cmp dword ptr [rsp+0x20], 0
    je gsc_done
    # luau_load empilhou a mensagem de erro: troca por nil no topo.
    mov rax, [rbx+0x28]
    cmp rax, r12
    jbe gsc_nil_push
    mov qword ptr [rax-0x10], 0
    mov dword ptr [rax-0x0c], 0
    jmp gsc_done
gsc_nil_push:
    mov qword ptr [rax], 0
    mov dword ptr [rax+0x0c], 0
    add qword ptr [rbx+0x28], 0x10
gsc_done:
    mov eax, 1
    jmp gsc_out
gsc_nil:
    mov rax, [rbx+0x28]
    mov qword ptr [rax], 0
    mov dword ptr [rax+0x0c], 0
    add qword ptr [rbx+0x28], 0x10
    mov eax, 1
gsc_out:
    add rsp, 0x30
    pop r12
    pop rbx
    pop rbp
    ret

# ------------------------------------------------- prep(L, DecompressResult*)
# Valida o argumento, acha o container e descomprime. 1 = resultado pronto.
.org 0x200
prep:
    push rbp
    mov rbp, rsp
    push rbx
    push r12
    push r13
    sub rsp, 0x18
    mov rbx, rdi                # L
    mov r12, rsi                # resultado

    mov rcx, [rbx+0x20]         # base (20836)
    mov rdx, [rbx+0x28]         # top (20836)
    mov rax, rdx
    sub rax, rcx
    cmp rax, 0x10
    jb prep_fail
    cmp dword ptr [rcx+0x0c], 9 # LUA_TUSERDATA
    jne prep_fail

    mov rdi, [rcx]              # Udata*
    call ptr_ok
    test eax, eax
    jz prep_fail
    mov r13, [rdi+0x10]         # objeto da instância
    mov rdi, r13
    call ptr_ok
    test eax, eax
    jz prep_fail
    cmp qword ptr [r13+8], r13  # invariante de Instance
    jne prep_fail

    mov rsi, [r13+0x118]        # ModuleScript
    mov rdi, rsi
    call ptr_ok
    test eax, eax
    jz prep_c2
    add rsi, 0x18
    mov rdi, r12
    call tenta
    test eax, eax
    jnz prep_ok

prep_c2:
    mov rsi, [r13+0x170]        # LocalScript
    mov rdi, rsi
    call ptr_ok
    test eax, eax
    jz prep_fail
    add rsi, 0x18
    mov rdi, r12
    call tenta
    test eax, eax
    jnz prep_ok

prep_fail:
    xor eax, eax
    jmp prep_out
prep_ok:
    mov eax, 1
prep_out:
    add rsp, 0x18
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

# ------------------------------------- tenta(DecompressResult*, EngineString*)
# Valida o conteúdo e chama o descompressor do motor. 1 = ok.
.org 0x300
tenta:
    push rbx
    mov rbx, rdi
    mov rdi, rsi
    call valid_str
    test eax, eax
    jz tenta_no
    mov rsi, rdi                # valid_str preserva rdi
    mov rdi, rbx
    call qword ptr [rip+slot_decompress]
    movzx eax, byte ptr [rbx+0x18]
    test eax, eax
    jz tenta_no
    mov eax, 1
    jmp tenta_out
tenta_no:
    xor eax, eax
tenta_out:
    pop rbx
    ret

# ------------------------------------------------ valid_str(EngineString*)
# 1 = EngineString plausível e conteúdo que parece container; preserva rdi.
.org 0x380
valid_str:
    movzx eax, byte ptr [rdi]
    test al, 1
    jz valid_short
    mov rcx, [rdi+8]            # tamanho no formato longo
    cmp rcx, 12
    jb valid_no
    mov rdx, 0x1000000          # 16 MiB
    cmp rcx, rdx
    jae valid_no
    mov rdx, [rdi+0x10]         # dados
    push rdi
    push rcx
    mov rdi, rdx
    call ptr_ok
    pop rcx
    pop rdi
    test eax, eax
    jz valid_no
    push rdi
    mov rsi, rcx
    mov rdi, rdx
    call sniff
    pop rdi
    ret
valid_short:
    shr eax, 1                  # capacidade inline do motor é 22
    cmp eax, 8
    jbe valid_no
    cmp eax, 22
    ja valid_no
    push rdi
    lea rdi, [rdi+1]
    mov esi, eax
    call sniff
    pop rdi
    ret
valid_no:
    xor eax, eax
    ret

# ---------------------------------------------- sniff(dados, tamanho) -> 1/0
# Aceita o header de 8 bytes do motor ou o container cifrado cujo texto claro
# é "RSB1" + tamanho + frame zstd. Não chama nada e não escreve em rdi/rsi.
.org 0x400
sniff:
    cmp rsi, 12
    jb sniff_no0
    movabs rax, 0xe009325b4a107a52
    cmp qword ptr [rdi], rax
    je sniff_yes0

    sub rsp, 0x18
    movzx eax, byte ptr [rdi]   # seed = (raw ^ "RSB1") + 00 d7 ae 85
    xor eax, 0x52
    mov byte ptr [rsp+8], al
    movzx eax, byte ptr [rdi+1]
    xor eax, 0x53
    add eax, 0xd7
    mov byte ptr [rsp+9], al
    movzx eax, byte ptr [rdi+2]
    xor eax, 0x42
    add eax, 0xae
    mov byte ptr [rsp+10], al
    movzx eax, byte ptr [rdi+3]
    xor eax, 0x31
    add eax, 0x85
    mov byte ptr [rsp+11], al

    xor ecx, ecx                # i
    xor r8d, r8d                # 0x29*i
sn_loop:
    mov eax, ecx
    and eax, 3
    movzx edx, byte ptr [rsp+rax+8]
    add edx, r8d
    movzx eax, byte ptr [rdi+rcx]
    xor eax, edx
    mov byte ptr [rsp+rcx], al
    add r8d, 0x29
    inc ecx
    cmp ecx, 12
    jb sn_loop

    cmp dword ptr [rsp], 0x31425352     # "RSB1"
    jne sniff_no
    cmp dword ptr [rsp+8], 0xfd2fb528   # zstd magic no +8
    jne sniff_no
    add rsp, 0x18
sniff_yes0:
    mov eax, 1
    ret
sniff_no:
    add rsp, 0x18
sniff_no0:
    xor eax, eax
    ret

# ----------------------------------------------------------- ptr_ok(rdi)
# 1 = ponteiro canônico de heap, alinhado a 8. Só clobber rax.
.org 0x4c0
ptr_ok:
    movabs rax, 0x550000000000
    cmp rdi, rax
    jb ptrok_no
    movabs rax, 0x7fffffffffff
    cmp rdi, rax
    ja ptrok_no
    test dil, 7
    jnz ptrok_no
    mov eax, 1
    ret
ptrok_no:
    xor eax, eax
    ret

.org 0x500
chunkname:
    .asciz "=getscriptclosure"
