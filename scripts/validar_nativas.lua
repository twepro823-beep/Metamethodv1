-- Validação curta do bloco de nativas (getrawmetatable/setreadonly/setrawmetatable/
-- getconstant/getupvalue). Só mexe em tabelas e closures criadas pelo próprio
-- script; não toca no estado do jogo. Cada passo vai em pcall para um erro não
-- esconder os seguintes.
local function log(...)
    print("[val]", ...)
end

-- Baseline: o que o próprio jogo considera "readonly".
do
    local t = {}
    table.freeze(t)
    log("freeze isfrozen", table.isfrozen(t))
    local ok, err = pcall(function()
        t.x = 1
    end)
    log("freeze rawset", ok, tostring(err))
end

-- setreadonly: escreve o byte e o Lua tem que enxergar via table.isfrozen e
-- recusar a escrita (é o mesmo flag que o motor checa).
do
    local t = { a = 1 }
    log("sro antes", table.isfrozen(t))
    local ok, err = pcall(setreadonly, t, true)
    log("sro chamada", ok, tostring(err))
    log("sro depois", table.isfrozen(t))
    local ok2, err2 = pcall(function()
        t.b = 2
    end)
    log("sro rawset", ok2, tostring(err2))
    -- e o caminho inverso: uma tabela congelada pelo jogo volta a aceitar escrita
    local f = {}
    table.freeze(f)
    setreadonly(f, false)
    log("sro descongela", table.isfrozen(f))
end

-- getrawmetatable/setrawmetatable: compara o metatable devolvido e vê se a
-- troca realmente vale para o motor.
do
    local mt = { __index = function() return 7 end }
    local obj = setmetatable({}, mt)
    log("grm", type(getrawmetatable(obj)), getrawmetatable(obj) == mt)
    local ok, err = pcall(setrawmetatable, obj, {})
    log("srm chamada", ok, tostring(err))
    log("srm mt igual", getrawmetatable(obj) == mt)
    local ok2, v = pcall(function() return obj.x end)
    log("srm index", ok2, v)
end

-- A closure precisa CAPTURAR o upvalue: uma função que só devolve outra closure
-- que captura tem 0 upvalues.
local segredo = "up"
local function f()
    return 41 + 1, "const", segredo
end
log("f antes", f())
-- setupvalue usa o `lua_setupvalue` do payload (aux_upvalue do próprio jogo):
-- se passar, a closure TEM 1 upvalue e o problema é só o blob do getupvalue.
local oks, errs = pcall(debug.setupvalue, f, 1, "trocado")
log("su", oks, tostring(errs))
log("f depois", f())
log("const1", debug.getconstant(f, 1))
log("const2", debug.getconstant(f, 2))
local ok, v = pcall(debug.getupvalue, f, 1)
log("gu1", ok, tostring(v))
local ok2, lista = pcall(debug.getupvalues, f)
log("gus", ok2, ok2 and #lista or tostring(lista))
local ok3, c = pcall(debug.getconstant, f, 99)
log("const_fora", ok3, tostring(c))

log("fim")
