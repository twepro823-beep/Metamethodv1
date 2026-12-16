-- Teste ao vivo de hooks, constantes, upvalues, getgc e novos metodos na 2.746 (Tipsy).
local function chk(nome, ok)
    print((ok and "OK " or "FALHA ") .. nome)
end

-- 1. debug.getconstant / debug.setconstant
local function fn_const()
    return "const_antes"
end
chk("getconstant", debug.getconstant(fn_const, 1) == "const_antes")
debug.setconstant(fn_const, 1, "const_depois")
chk("setconstant", fn_const() == "const_depois")

-- 2. debug.getupvalue / debug.setupvalue
local segredo = 42
local function fn_up()
    return segredo
end
chk("getupvalue", debug.getupvalue(fn_up, 1) == 42)
debug.setupvalue(fn_up, 1, 99)
chk("setupvalue", fn_up() == 99)

-- 3. getgc
local gc_funcs = getgc()
chk("getgc funcoes", type(gc_funcs) == "table" and #gc_funcs > 10)
local gc_all = getgc(true)
chk("getgc tabelas", type(gc_all) == "table" and #gc_all >= #gc_funcs)

-- 4. hookfunction + isfunctionhooked + restorefunction
local function soma(a, b)
    return a + b
end
chk("isfunctionhooked false", not isfunctionhooked(soma))
local orig_soma
orig_soma = hookfunction(soma, function(a, b)
    return orig_soma(a, b) * 10
end)
chk("isfunctionhooked true", isfunctionhooked(soma))
chk("hookfunction ativo", soma(2, 3) == 50)
restorefunction(soma)
chk("restorefunction ativo", not isfunctionhooked(soma) and soma(2, 3) == 5)

-- 5. hookmetamethod(__namecall) + getnamecallmethod + setnamecallmethod + erro seguro
local orig_nc
orig_nc = hookmetamethod(game, "__namecall", function(self, ...)
    local m = getnamecallmethod()
    if self == game and m == "FindService" then
        setnamecallmethod("GetService")
        return orig_nc(self, ...)
    end
    if self == game and m == "GetService" and select(1, ...) == "__LUARIA_ERR__" then
        error("erro_proposital_namecall")
    end
    return orig_nc(self, ...)
end)
local ok_svc, svc = pcall(function()
    return game:FindService("Players")
end)
chk("hookmetamethod __namecall + setnamecallmethod", ok_svc and svc == game:GetService("Players"))
local ok_err = pcall(function()
    return game:GetService("__LUARIA_ERR__")
end)
chk("namecall erro nao vaza profundidade", (not ok_err) and getnamecallmethod() == nil)
hookmetamethod(game, "__namecall", orig_nc)

-- 6. hookmetamethod(__index) em userdata
local orig_idx
local viu_index = false
orig_idx = hookmetamethod(game, "__index", function(self, k)
    if self == game and k == "__LUARIA_IDX_PROBE__" then
        viu_index = true
        return 12345
    end
    return orig_idx(self, k)
end)
local v_idx = game.__LUARIA_IDX_PROBE__
hookmetamethod(game, "__index", orig_idx)
chk("hookmetamethod __index em userdata", viu_index and v_idx == 12345)

-- 7. getcallingscript
chk("getcallingscript existe", type(getcallingscript) == "function" and getcallingscript() == nil)

print("LUARIA_HOOKS_FIM")
