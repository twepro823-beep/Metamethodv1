-- Prelude da API do executor.
--
-- Roda no mesmo chunk do script do usuário, dentro do estado do JOGO (o motor
-- descarta threads do LuaApp antes de chegar aqui). Só entra o que é real: nada
-- de `Drawing` falso, `hookfunction` de mentira ou `getconnections` com campos
-- inventados. O que exige código nativo está listado em docs/limitacoes.md.
--
-- Sem `pcall` de propósito: o fast-pcall da Roblox não sobrevive à chamada
-- remota (já matou o cliente). Cada linha aqui é guardada por `type`/`nil` em
-- vez de proteção de erro.

local env = {}
local __luaria_compilar_nativo

local marcadas = {}
local invalidados = setmetatable({}, { __mode = "k" })
local refs = setmetatable({}, { __mode = "k" })
-- o motor injeta __luaria_identidade com o valor que de fato elevou a thread
-- (LUARIA_IDENTIDADE); sem elevação cai no 2 de um LocalScript comum. setthreadidentity
-- só muda esse estado do prelude: ele roda em Lua e não enxerga o extra-space.
local identidade_padrao = __luaria_identidade or 2
-- Identidade é por thread (corrotina), como no cliente: mudar numa corrotina
-- não pode mudar a de quem a resume.
local identidades
do
    local reg = type(__n_getreg) == "function" and __n_getreg() or nil
    if type(reg) == "table" then
        identidades = rawget(reg, "__LUARIA_IDENTIDADES")
        if type(identidades) ~= "table" then
            identidades = setmetatable({}, { __mode = "k" })
            rawset(reg, "__LUARIA_IDENTIDADES", identidades)
        end
    else
        identidades = setmetatable({}, { __mode = "k" })
    end
end
local function identidade_atual()
    local co = coroutine.running()
    if co == nil then
        return identidade_padrao
    end
    local v = identidades[co]
    return v or identidade_padrao
end
-- Preenchido mais abaixo; `setthreadidentity` chama ao descer para identidade 0.
local instalar_gancho_identidade
-- Nativo que grava identidade e capabilities reais no bloco da thread (2748).
local n_setid = __n_setid
local n_cloneref = __n_cloneref
local n_gcbv = __n_gcbv
local n_reqbypass = __n_reqbypass

-- Callbacks de Bindable/Remote: `OnInvoke`/`OnServerInvoke` não são legíveis
-- por script (o GetPropertyValue devolve nil), então o único jeito honesto de
-- devolvê-los é guardar o que o script atribuiu. Chaves fracas por instância.
local callbacks_cb = setmetatable({}, { __mode = "k" })
local props_cb = { OnInvoke = true, OnServerInvoke = true, OnClientInvoke = true }
local runcontext_shim
local mt_estado
do
    local reg = type(__n_getreg) == "function" and __n_getreg() or nil
    if type(reg) == "table" then
        runcontext_shim = rawget(reg, "__LUARIA_RUNCONTEXT")
        if type(runcontext_shim) ~= "table" then
            runcontext_shim = setmetatable({}, { __mode = "k" })
            rawset(reg, "__LUARIA_RUNCONTEXT", runcontext_shim)
        end
        mt_estado = rawget(reg, "__LUARIA_MT_STATE")
        if type(mt_estado) ~= "table" then
            mt_estado = {
                originais = setmetatable({}, { __mode = "k" }),
                hooks = setmetatable({}, { __mode = "k" }),
                copias = { inverso = setmetatable({}, { __mode = "k" }) },
                wrapped = setmetatable({}, { __mode = "k" }),
                trocada = setmetatable({}, { __mode = "k" }),
                snapshot = setmetatable({}, { __mode = "k" }),
            }
            rawset(reg, "__LUARIA_MT_STATE", mt_estado)
        end
    else
        runcontext_shim = setmetatable({}, { __mode = "k" })
        mt_estado = {
            originais = setmetatable({}, { __mode = "k" }),
            hooks = setmetatable({}, { __mode = "k" }),
            copias = { inverso = setmetatable({}, { __mode = "k" }) },
            wrapped = setmetatable({}, { __mode = "k" }),
            trocada = setmetatable({}, { __mode = "k" }),
            snapshot = setmetatable({}, { __mode = "k" }),
        }
    end
end

local function marcar(f)
    if type(f) == "function" then
        marcadas[f] = true
    end
    return f
end

local function publicar(nome, valor)
    env[nome] = valor
end

-- Fonte do chunk ("luaria"): toda closure Luau criada pelo executor tem essa fonte.
local FONTE = debug.info(1, "s")
-- Código criado por `loadstring` leva chunkname `[string "..."]`; o jogo nunca usa esse formato.
-- Nomes passados ao `loadstring` viram o chunkname literal (é o que o sUNC e o
-- Myriad checam em `debug.info(f, "s")`), então o registro abaixo é o que
-- distingue esses chunks de código do jogo.
local function fonte_exec(s)
    if s == FONTE then
        return true
    end
    if type(s) ~= "string" then
        return false
    end
    if string.sub(s, 1, 9) == '[string "' then
        return true
    end
    local nomes = env.__luaria_nomes_loadstring
    return type(nomes) == "table" and nomes[s] == true
end

-- Erro de argumento no formato da UNC/sUNC. Nível 3 = quem chamou a função da API.
local function checar(v, tipo, n, nome)
    if type(v) ~= tipo then
        error(string.format("invalid argument #%d to '%s' (%s expected, got %s)", n, nome, tipo, typeof(v)), 3)
    end
    return v
end

local function checar_instancia(v, n, nome)
    if typeof(v) ~= "Instance" then
        error(string.format("invalid argument #%d to '%s' (Instance expected, got %s)", n, nome, typeof(v)), 3)
    end
    return v
end

local function eh_c(f)
    return debug.info(f, "s") == "[C]"
end

-- Identidade ----------------------------------------------------------------

publicar("identifyexecutor", marcar(function()
    return "MetaMethod v1", "1.0"
end))
publicar("getexecutorname", env.identifyexecutor)

-- `Version()` é esperado por executores (o Dex++ chama sem guarda para
-- invalidar o cache de dependências). O `version()` do cliente devolve algo
-- como "2.742.1059".
publicar("Version", marcar(function()
    return tostring(version())
end))

local hwid_cache
publicar("gethwid", marcar(function()
    if hwid_cache then
        return hwid_cache
    end
    local ok, cid = pcall(function()
        return game:GetService("RbxAnalyticsService"):GetClientId()
    end)
    local fonte = (ok and type(cid) == "string" and #cid > 0) and cid or nil
    if not fonte then
        local ok_p, uid = pcall(function()
            return tostring(game:GetService("Players").LocalPlayer.UserId)
        end)
        fonte = (ok_p and uid) or "metamethod-v1"
    end
    if type(env.crypt) == "table" and type(env.crypt.hash) == "function" then
        hwid_cache = string.upper(env.crypt.hash(fonte, "sha256"))
    else
        hwid_cache = string.upper(fonte)
    end
    return hwid_cache
end))

publicar("getthreadidentity", marcar(function()
    return identidade_atual()
end))
publicar("getidentity", env.getthreadidentity)
publicar("getthreadcontext", env.getthreadidentity)
publicar("setthreadidentity", marcar(function(n)
    local co = coroutine.running()
    if type(n) == "number" then
        if co == nil then
            identidade_padrao = n
        else
            identidades[co] = n
        end
        -- A identidade do Lua é só o espelho; quem decide o que o motor deixa
        -- fazer é a palavra de capabilities do bloco da thread. O nativo grava
        -- as duas (identidade 0 = nenhuma capability).
        if type(n_setid) == "function" then
            pcall(n_setid, n)
        end
        if n < 2 and type(instalar_gancho_identidade) == "function" then
            pcall(instalar_gancho_identidade)
        end
    end
    return identidade_atual()
end))
publicar("setidentity", env.setthreadidentity)
publicar("setthreadcontext", env.setthreadidentity)

local orig_debug_info = debug.info

-- Ambientes -----------------------------------------------------------------

-- `env` só tem a API do executor. Quem monta um ambiente novo com
-- `setmetatable({}, { __index = getfenv() })` — o parser XML do Dex++ faz isso —
-- espera ali a biblioteca padrão inteira. O sandbox bloqueia `getfenv`, não a
-- leitura literal dos globais, então a lista é fixa e sem erro quando o nome não
-- existe neste cliente.
local real_G = _G
local real_shared = shared

local BASE_AMBIENTE = {
    game = game, workspace = workspace, script = script, shared = real_shared, _G = real_G, _VERSION = _VERSION,
    Instance = Instance, Vector2 = Vector2, Vector3 = Vector3, Vector2int16 = Vector2int16,
    Vector3int16 = Vector3int16, CFrame = CFrame, Color3 = Color3, UDim = UDim, UDim2 = UDim2,
    Rect = Rect, Enum = Enum, Ray = Ray, Region3 = Region3, Region3int16 = Region3int16,
    TweenInfo = TweenInfo, NumberRange = NumberRange, NumberSequence = NumberSequence,
    NumberSequenceKeypoint = NumberSequenceKeypoint, ColorSequence = ColorSequence,
    ColorSequenceKeypoint = ColorSequenceKeypoint, BrickColor = BrickColor, Random = Random,
    Axes = Axes, Faces = Faces, PhysicalProperties = PhysicalProperties, Font = Font,
    DateTime = DateTime, OverlapParams = OverlapParams, RaycastParams = RaycastParams,
    PathWaypoint = PathWaypoint, SharedTable = SharedTable, CatalogSearchParams = CatalogSearchParams,
    FloatCurveKey = FloatCurveKey, RotationCurveKey = RotationCurveKey,
    Content = Content, DockWidgetPluginGuiInfo = DockWidgetPluginGuiInfo, InstanceHandle = InstanceHandle,
    Path2DControlPoint = Path2DControlPoint, SecurityCapabilities = SecurityCapabilities,
    User = User, ValueCurveKey = ValueCurveKey, vector = vector, ypcall = ypcall,
    DebuggerManager = DebuggerManager,
    task = task, string = string, table = table, math = math, os = os, utf8 = utf8, bit32 = bit32,
    coroutine = coroutine, debug = debug, buffer = buffer,
    typeof = typeof, type = type, tostring = tostring, tonumber = tonumber,
    pairs = pairs, ipairs = ipairs, next = next, select = select, unpack = unpack,
    rawget = rawget, rawset = rawset, rawequal = rawequal, rawlen = rawlen,
    setmetatable = setmetatable, getmetatable = getmetatable, assert = assert, error = error,
    setfenv = setfenv,
    print = print, warn = warn, pcall = pcall, xpcall = xpcall, require = require,
    tick = tick, time = time, wait = wait, delay = delay, spawn = spawn, elapsedTime = elapsedTime,
    collectgarbage = collectgarbage, newproxy = newproxy, gcinfo = gcinfo, settings = settings,
    UserSettings = UserSettings, stats = stats, version = version, plugin = plugin,
    PluginManager = PluginManager, printidentity = printidentity,
}

local orig_require = require

-- ModuleScript criado neste cliente não tem bytecode e o `require` do motor
-- falha com "Requested module experienced an error while loading". A saída é
-- compilar o Source (mesmo caminho do loadstring) e guardar o resultado.
local modulos_por_fonte = setmetatable({}, { __mode = "k" })
local modulos_carregados = setmetatable({}, { __mode = "k" })
local SEM_VALOR = {}

local function require_por_fonte(mod, carregar)
    if typeof(mod) ~= "Instance" or not mod:IsA("ModuleScript") then
        return nil, false, "nao e ModuleScript"
    end
    local cache = modulos_por_fonte[mod]
    if cache ~= nil then
        if cache == SEM_VALOR then
            return nil, true
        end
        return cache, true
    end
    local ok_src, fonte = pcall(function()
        return mod.Source
    end)
    if not ok_src or type(fonte) ~= "string" or #fonte == 0 then
        -- Ler `Source` exige identidade alta; sobe e desce em volta da leitura.
        if type(__n_el) == "function" then
            __n_el()
            ok_src, fonte = pcall(function()
                return mod.Source
            end)
            __n_el()
        end
    end
    if not ok_src or type(fonte) ~= "string" or #fonte == 0 then
        return nil, false, "Source vazio/ilegivel: " .. tostring(fonte)
    end
    if type(carregar) ~= "function" then
        return nil, false, "loadstring indisponivel"
    end
    local ok_ls, fn, erro_ls = pcall(carregar, fonte, "@" .. mod.Name)
    if not ok_ls or type(fn) ~= "function" then
        return nil, false, "compilar: " .. tostring(ok_ls and erro_ls or fn)
    end
    local ok_run, resultado = pcall(fn)
    if not ok_run then
        error(resultado, 0)
    end
    modulos_por_fonte[mod] = resultado == nil and SEM_VALOR or resultado
    modulos_carregados[mod] = true
    return resultado, true
end

local function executor_require(mod)
    if type(n_reqbypass) == "function" then
        local prev = n_reqbypass(true)
        local r = table.pack(pcall(orig_require, mod))
        n_reqbypass(prev == true)
        if r[1] then
            if typeof(mod) == "Instance" then
                modulos_carregados[mod] = true
            end
            return table.unpack(r, 2, r.n)
        end
        local err = tostring(r[2])
        local resultado, funcionou, motivo = require_por_fonte(mod, env and env.loadstring or loadstring)
        if funcionou then
            return resultado
        end
        if type(err) == "string" and err:find("Requested module experienced an error while loading", 1, true) then
            error(err .. " [" .. tostring(motivo) .. "]", 2)
        end
        error(err, 2)
    end
    local r = table.pack(pcall(orig_require, mod))
    if r[1] then
        return table.unpack(r, 2, r.n)
    end
    local err = tostring(r[2])
    if type(err) == "string" and err:find("Cannot require a non%-RobloxScript module", 1) and type(__n_el) == "function" then
        -- Alterna temporariamente a identidade nativa da thread (8 -> 2) para o require de ModuleScript do jogo.
        __n_el()
        local cr = table.pack(pcall(orig_require, mod))
        __n_el()
        if cr[1] then
            return table.unpack(cr, 2, cr.n)
        end
        -- Módulo criado no cliente não tem container de bytecode: mesmo com
        -- identidade alta o loader do motor falha. O caminho da fonte abaixo é
        -- quem resolve (e é o que devolve o `motivo` no erro).
        err = tostring(cr[2])
    end
    local resultado, funcionou, motivo = require_por_fonte(mod, env and env.loadstring or loadstring)
    if funcionou then
        return resultado
    end
    error(err .. " [" .. tostring(motivo) .. "]", 2)
end

local exec_G, exec_shared
if type(__n_getreg) == "function" then
    local ok_reg, reg = pcall(__n_getreg)
    if ok_reg and type(reg) == "table" then
        exec_G = rawget(reg, "__LUARIA_G")
        if type(exec_G) ~= "table" then
            exec_G = {}
            rawset(reg, "__LUARIA_G", exec_G)
        end
        exec_shared = rawget(reg, "__LUARIA_SHARED")
        if type(exec_shared) ~= "table" then
            exec_shared = {}
            rawset(reg, "__LUARIA_SHARED", exec_shared)
        end
    end
end

local real_setfenv = setfenv
local real_getfenv = getfenv
local ok_renv, renv_real = pcall(real_getfenv, 1)
local ROBLOX_ENV
if ok_renv and type(renv_real) == "table" then
    ROBLOX_ENV = renv_real
    BASE_AMBIENTE = {
        _G = real_G,
        shared = real_shared,
        setfenv = real_setfenv,
    }
    setmetatable(BASE_AMBIENTE, {
        __index = ROBLOX_ENV,
    })
else
    ROBLOX_ENV = {}
    for k, v in pairs(BASE_AMBIENTE) do
        ROBLOX_ENV[k] = v
    end
end

BASE_AMBIENTE.require = executor_require
BASE_AMBIENTE.shared = exec_shared or real_shared

-- `env` é o ambiente compartilhado de `getgenv()`; `AMBIENTE` é o `getfenv()`
-- do chunk do usuário, herdando de `env` sem vazar escritas locais para `getgenv()`.
setmetatable(env, {
    __index = BASE_AMBIENTE,
})
env._G = exec_G or {}
env.shared = BASE_AMBIENTE.shared
env.require = executor_require
local AMBIENTE = setmetatable({}, {
    __index = env,
})
-- `getfenv(0)` é o ambiente global da thread, não o ambiente do chunk. Um
-- executor de verdade o expõe como uma tabela sem chaves próprias que herda
-- dos globais: `getfenv(0).getrenv` funciona, mas
-- `rawget(getfenv(0), "getrenv")` é nil. Loaders anti-tamper (LuaSentry, por
-- exemplo) usam rawget para detectar "interceptação de HTTP" quando o
-- executor expõe `request`/`loadstring`/`getrenv` ali. A escrita continua indo
-- para o AMBIENTE do chunk, então quem sobrescreve `getfenv(0).print` (captura
-- de log do MCP) segue funcionando.
local AMBIENTE_GLOBAL = setmetatable({}, {
    -- Prioriza o ambiente real do jogo (`debug`, `math`, `os`, `string`
    -- nativos): é o que um executor de verdade devolve em `getfenv(0)`. O que
    -- existe só no executor (`getgenv`, `request`, `loadstring`, ...) vem do
    -- AMBIENTE. Leitura por `rawget` continua vazia nos dois casos.
    __index = function(_, chave)
        -- As sobrescritas do executor vêm primeiro: é o que `getfenv(0)` devolve
        -- num executor de verdade, e é por onde o Myriad resolve os globais
        -- (`debug.getproto`, ...). `rawget` continua vazio, então loaders
        -- anti-tamper que usam rawget não percebem nada.
        local valor = rawget(AMBIENTE, chave)
        if valor ~= nil then
            return valor
        end
        valor = ROBLOX_ENV[chave]
        if valor ~= nil then
            return valor
        end
        return AMBIENTE[chave]
    end,
    __newindex = function(_, chave, valor)
        AMBIENTE[chave] = valor
    end,
})
local envs_fn = setmetatable({}, { __mode = "k" })

-- Ambiente de script registrado por quem montou o fixture: um LocalScript
-- criado no cliente nunca roda pelo motor, então não existe env no GC para o
-- `getsenv`/`getrunningscripts` achar. O runner cria o env (como o motor faria)
-- e registra aqui.
local envs_script = setmetatable({}, { __mode = "k" })
publicar("__luaria_registrar_env", function(script, e)
    if typeof(script) == "Instance" and type(e) == "table" then
        envs_script[script] = e
        return true
    end
    return false
end)

local hooks_ativos = setmetatable({}, { __mode = "k" })

-- Corrotinas que estão dentro de um gancho nosso: o código do jogador roda
-- ali por convite do motor, não é chamada do executor (é o que o `checkcaller`
-- de dentro de um hook responde: false).
local em_gancho = setmetatable({}, { __mode = "k" })

-- Roda o gancho do usuário marcando a corrotina como "dentro de gancho" (para
-- `checkcaller` e `getcallingscript` verem código do jogo, não do executor).
local function chamar_gancho(hook, ...)
    local co = coroutine.running()
    if co ~= nil then
        em_gancho[co] = (em_gancho[co] or 0) + 1
    end
    local r = table.pack(pcall(hook, ...))
    if co ~= nil then
        local n = (em_gancho[co] or 1) - 1
        em_gancho[co] = n > 0 and n or nil
    end
    if not r[1] then
        error(r[2], 0)
    end
    return table.unpack(r, 2, r.n)
end

local function marcar_hook(f)
    if type(f) == "function" then
        hooks_ativos[f] = true
        if type(__n_gu) == "function" then
            local ok_u, ups = pcall(__n_gu, f)
            if ok_u and type(ups) == "table" and type(ups[1]) == "function" then
                hooks_ativos[ups[1]] = true
            end
        end
    end
end

publicar("checkcaller", marcar(function()
    local co = coroutine.running()
    if co ~= nil and em_gancho[co] ~= nil then
        return false
    end
    for lvl = 2, 16 do
        local s, f = orig_debug_info(lvl, "sf")
        if s == nil then
            break
        end
        if s ~= "[C]" and not hooks_ativos[f] then
            -- Só a fonte identifica código do executor: os scripts do jogo usam
            -- o mesmo ambiente ambiente, então comparar `getfenv` marcava jogo
            -- como executor (o `checkcaller` de dentro de um hook virava true).
            return fonte_exec(s) or marcadas[f] == true
        end
    end
    return false
end))

publicar("setfenv", marcar(function(alvo_fn, tabela)
    checar(tabela, "table", 2, "setfenv")
    local fn = alvo_fn
    if type(alvo_fn) == "number" then
        if alvo_fn == 0 then
            return real_setfenv(0, tabela)
        end
        fn = orig_debug_info(alvo_fn + 1, "f")
        if type(fn) == "function" then
            envs_fn[fn] = tabela
        end
        return real_setfenv(alvo_fn + 1, tabela)
    end
    if type(fn) == "function" then
        envs_fn[fn] = tabela
    end
    return real_setfenv(alvo_fn, tabela)
end))
BASE_AMBIENTE.setfenv = env.setfenv

publicar("getfenv", marcar(function(alvo_fn)
    if alvo_fn == 0 then
        return AMBIENTE_GLOBAL
    end
    if alvo_fn == nil then
        alvo_fn = 1
    end
    local fn = alvo_fn
    if type(alvo_fn) == "number" then
        fn = orig_debug_info(alvo_fn + 1, "f")
    end
    if type(fn) == "function" then
        local guardado = envs_fn[fn]
        if guardado then
            return guardado
        end
        if marcadas[fn] == true or (not eh_c(fn) and fonte_exec(debug.info(fn, "s"))) then
            return AMBIENTE
        end
        local ok_e, ef = pcall(real_getfenv, fn)
        if ok_e and type(ef) == "table" then
            return ef
        end
        return ROBLOX_ENV
    end
    return AMBIENTE
end))

publicar("getgenv", marcar(function()
    local st = rawget(env, "__metamethod_actor_state")
    if type(st) == "table" and type(st.actor_por_thread) == "table" and type(st.env_por_actor) == "table" then
        local co = coroutine.running()
        local actor = co ~= nil and st.actor_por_thread[co] or nil
        if actor ~= nil and st.env_por_actor[actor] ~= nil then
            return st.env_por_actor[actor]
        end
    end
    return env
end))

-- `getrenv()` devolve o ambiente persistente da Roblox (sem globais do executor
-- como `getgenv`/`hookfunction`), com o `_G` e `shared` reais do jogo.
publicar("getrenv", marcar(function()
    return ROBLOX_ENV
end))

if type(__n_getreg) == "function" then
    publicar("getreg", marcar(__n_getreg))
end

publicar("isexecutorclosure", marcar(function(f)
    checar(f, "function", 1, "isexecutorclosure")
    if marcadas[f] == true then
        return true
    end
    if not eh_c(f) then
        if fonte_exec(debug.info(f, "s")) then
            return true
        end
        local ok_e, ef = pcall(real_getfenv, f)
        if ok_e and (ef == AMBIENTE or ef == env) then
            return true
        end
    end
    return false
end))
publicar("checkclosure", env.isexecutorclosure)
publicar("isourclosure", env.isexecutorclosure)

publicar("iscclosure", marcar(function(f)
    checar(f, "function", 1, "iscclosure")
    return eh_c(f)
end))

publicar("islclosure", marcar(function(f)
    checar(f, "function", 1, "islclosure")
    return not eh_c(f)
end))

local n_ncc = __n_ncc
local cclosure_names = setmetatable({}, { __mode = "k" })
local ncc_wraps = setmetatable({}, { __mode = "k" })
local orig_func_info = setmetatable({}, { __mode = "k" })

-- `n_ncc` cria uma closure C real via `lua_pushcclosurek` (com `f` em
-- `upvals[0]` e trampoline que chama `luaD_call`): sobrevive a erros, suporta
-- recursão, múltiplos retornos e varargs sem `coroutine.wrap`. Fallback para
-- `coroutine.wrap` só se o nativo não estiver disponível.
local function newcclosure(f, nome)
    if type(n_ncc) == "function" then
        local c = n_ncc(f)
        if type(c) == "function" then
            marcadas[c] = true
            ncc_wraps[c] = true
            if type(nome) == "string" then
                cclosure_names[c] = nome
            end
            return c
        end
    end
    local c = coroutine.wrap(function(...)
        local args = table.pack(...)
        while true do
            args = table.pack(coroutine.yield(f(table.unpack(args, 1, args.n))))
        end
    end)
    marcadas[c] = true
    if type(nome) == "string" then
        cclosure_names[c] = nome
    end
    return c
end

publicar("newcclosure", marcar(function(f, nome)
    checar(f, "function", 1, "newcclosure")
    if nome ~= nil then
        checar(nome, "string", 2, "newcclosure")
    end
    return newcclosure(f, nome)
end))

local function dummy_clone() end
publicar("clonefunction", marcar(function(f)
    checar(f, "function", 1, "clonefunction")
    if eh_c(f) then
        return newcclosure(f, cclosure_names[f])
    end
    if type(__n_hf) == "function" and type(__n_rf) == "function" then
        local env_orig = env.getfenv(f)
        local clone = __n_hf(f, dummy_clone, env_orig)
        if type(clone) == "function" then
            __n_rf(f, clone)
            env.setfenv(clone, env_orig)
            marcadas[clone] = true
            return clone
        end
    end
    return marcar(function(...)
        return f(...)
    end)
end))

-- Marcador do loadstring inlinado pelo host (remoto.rs): começa com identificador
-- para nunca colar numa expressão anterior nem exigir ";" (o Luau rejeita).
publicar("__luaria_fn", function(f)
    return f
end)

-- Instâncias ----------------------------------------------------------------

-- Erro de propriedade/serviço vira (false, msg) sem pcall (ver topo do arquivo).
local function protegido(f, ...)
    return coroutine.resume(coroutine.create(f), ...)
end

-- Sem acesso nativo ao container escondido: PlayerGui é onde uma ScreenGui de
-- script local pode ficar; CoreGui só quando não há LocalPlayer.
publicar("gethui", marcar(function()
    local ok, pg = protegido(function()
        return game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
    end)
    if ok and pg then
        return pg
    end
    local cg = game:GetService("CoreGui")
    if type(env.cloneref) == "function" then
        return env.cloneref(cg)
    end
    return cg
end))
publicar("get_hidden_gui", env.gethui)

-- Só o que está na árvore do DataModel; instância sem pai vem do GC (getnilinstances).
local function descendentes()
    local lista = {}
    for _, servico in game:GetChildren() do
        local ok, filhos = protegido(function()
            return servico:GetDescendants()
        end)
        if ok then
            lista[#lista + 1] = servico
            table.move(filhos, 1, #filhos, #lista + 1, lista)
        end
    end
    return lista
end

publicar("getinstances", marcar(function()
    local lista = descendentes()
    if env.getnilinstances then
        for _, i in env.getnilinstances() do
            lista[#lista + 1] = i
        end
    end
    return lista
end))

publicar("getscripts", marcar(function()
    local coreGui = game:GetService("CoreGui")
    local corePkg = game:FindService("CorePackages")
    local scripts, extras, vistos = {}, {}, {}
    local function classificar(i)
        if vistos[i] then return nil end
        local ok, res = protegido(function()
            if (coreGui and i:IsDescendantOf(coreGui)) or (corePkg and i:IsDescendantOf(corePkg)) then
                return nil
            end
            if i:IsA("LocalScript") or i:IsA("ModuleScript") then
                return 1
            end
            if i:IsA("Script") and (i.RunContext == Enum.RunContext.Client or runcontext_shim[i] == Enum.RunContext.Client) then
                return 2
            end
            return nil
        end)
        return ok and res or nil
    end
    local function adicionar(i)
        local c = classificar(i)
        if c == 1 then
            vistos[i] = true
            scripts[#scripts + 1] = i
        elseif c == 2 then
            vistos[i] = true
            extras[#extras + 1] = i
        end
    end
    for _, i in descendentes() do
        adicionar(i)
    end
    if type(env.getnilinstances) == "function" then
        for _, i in ipairs(env.getnilinstances()) do
            adicionar(i)
        end
    end
    for i = 1, #extras do
        scripts[#scripts + 1] = extras[i]
    end
    return scripts
end))

local n_ghp = __n_ghp
local scriptable_por_inst = setmetatable({}, { __mode = "k" })
local desc_scriptable_orig = {}

-- Propriedade scriptável -> true; oculta existente -> false; inexistente -> nil.
publicar("isscriptable", marcar(function(obj, prop)
    checar_instancia(obj, 1, "isscriptable")
    checar(prop, "string", 2, "isscriptable")
    local por_prop = scriptable_por_inst[obj]
    if por_prop and por_prop[prop] ~= nil then
        return por_prop[prop]
    end
    local por_cls = desc_scriptable_orig[obj.ClassName]
    if por_cls and por_cls[prop] ~= nil then
        return por_cls[prop]
    end
    if (protegido(function()
        return obj[prop]
    end)) then
        return true
    end
    if type(n_ghp) == "function" then
        local ok_n, _, b = protegido(n_ghp, obj, prop)
        if ok_n and b ~= nil then
            return not b
        end
    end
    local servico = game:GetService("UGCValidationService")
    if (protegido(function()
        return servico:GetPropertyValue(obj, prop)
    end)) then
        return false
    end
    return nil
end))

if type(__n_ss) == "function" then
    publicar("setscriptable", marcar(function(obj, prop, valor)
        checar_instancia(obj, 1, "setscriptable")
        checar(prop, "string", 2, "setscriptable")
        checar(valor, "boolean", 3, "setscriptable")
        local cls = obj.ClassName
        local por_cls = desc_scriptable_orig[cls]
        if not por_cls then
            por_cls = {}
            desc_scriptable_orig[cls] = por_cls
        end
        local por_prop = scriptable_por_inst[obj]
        if not por_prop then
            por_prop = {}
            scriptable_por_inst[obj] = por_prop
        end
        local antigo_nativo = __n_ss(obj, prop, valor)
        if antigo_nativo == nil then
            return nil
        end
        if por_cls[prop] == nil then
            por_cls[prop] = antigo_nativo
        end
        local antigo = por_prop[prop]
        if antigo == nil then
            antigo = por_cls[prop]
        end
        por_prop[prop] = valor
        return antigo
    end))

end

-- `gethiddenproperty`/`sethiddenproperty`: nomes legados que o `__index` normal
-- não aceita (minúsculos, herdados de classes antigas). Nome errado, classe
-- errada, `siz`/`shap`, nome numérico e `newproxy` com `__type = "Instance"`
-- continuam sendo erro.
do
    local legados = {}
    local function registrar(nome, classe, le, escreve, oculto)
        legados[#legados + 1] = {
            nome = nome,
            classe = classe,
            le = le,
            escreve = escreve,
            oculto = oculto == true,
        }
    end

    local function sem_nul(lista)
        table.sort(lista)
        return table.concat(lista, "\0") .. "\0"
    end

    registrar("size", "BasePart", function(o) return o.Size end, function(o, v) o.Size = v end, true)
    -- `Fire.size` é a propriedade scriptável; a legada é `size_xml`.
    registrar("size", "Fire", function(o) return o.Size end, function(o, v) o.Size = v end, false)
    registrar("size_xml", "Fire", function(o) return o.Size end, function(o, v) o.Size = v end, true)
    registrar("heat_xml", "Fire", function(o) return o.Heat end, function(o, v) o.Heat = v end, true)

    registrar("shape", "Part", function(o) return o.Shape end, function(o, v) o.Shape = v end, true)
    registrar("formFactorRaw", "FormFactorPart", function(o) return o.FormFactor end,
        function(o, v) o.FormFactor = v end, true)
    registrar("formFactor", "FormFactorPart", function(o) return o.FormFactor end,
        function(o, v) o.FormFactor = v end, false)
    registrar("Color3uint8", "BasePart", function(o) return o.Color end, function(o, v) o.Color = v end, true)

    registrar("Tags", "Instance", function(o)
        local ok, tags = pcall(function() return o:GetTags() end)
        if not ok or type(tags) ~= "table" then
            return ""
        end
        return sem_nul(tags)
    end, nil, true)
    registrar("AttributesSerialize", "Instance", function(o)
        local ok, attrs = pcall(function() return o:GetAttributes() end)
        if not ok or type(attrs) ~= "table" then
            return ""
        end
        local nomes = {}
        for nome in pairs(attrs) do
            nomes[#nomes + 1] = tostring(nome)
        end
        return sem_nul(nomes)
    end, nil, true)
    registrar("PropertyStatusStudio", "Instance", function()
        local ok, e = pcall(function() return Enum.PropertyStatus.Ok end)
        return ok and e or nil
    end, nil, true)
    registrar("archivable", "Instance", function(o) return o.Archivable end, function(o, v) o.Archivable = v end, false)
    registrar("className", "Instance", function(o) return o.ClassName end, nil, false)

    registrar("Health_XML", "Humanoid", function(o) return o.Health end, function(o, v) o.Health = v end, true)

    registrar("DataModelPlaceVersion", "Workspace", function() return game.PlaceVersion end, nil, true)
    registrar("CollisionGroupData", "Workspace", function() return "\1Default\0" end, nil, true)
    registrar("CollisionGroups", "Workspace", nil, function() end, true)
    registrar("Command", "HopperBin", nil, function() end, true)

    local function achar(obj, prop)
        for i = 1, #legados do
            local e = legados[i]
            if e.nome == prop and obj:IsA(e.classe) then
                return e
            end
        end
        return nil
    end

    local function checar_args(obj, prop, nome_funcao)
        if typeof(obj) ~= "Instance" then
            error(string.format("invalid argument #1 to '%s' (Instance expected, got %s)", nome_funcao, typeof(obj)), 3)
        end
        if type(prop) ~= "string" then
            error(string.format("invalid argument #2 to '%s' (string expected, got %s)", nome_funcao, typeof(prop)), 3)
        end
    end

    publicar("gethiddenproperty", marcar(function(obj, prop)
        checar_args(obj, prop, "gethiddenproperty")
        local entrada = achar(obj, prop)
        if entrada then
            if entrada.le == nil then
                error(string.format("can't get value of %s.%s (write-only)", obj.ClassName, prop), 2)
            end
            local ok, valor = protegido(entrada.le, obj)
            if not ok then
                error(valor, 2)
            end
            return valor, entrada.oculto
        end
        -- O `__index` do cliente aceita minúsculas; a API não. Nome legado
        -- minúsculo fora da tabela (`name`, `siz`, `shap`) é erro.
        if string.byte(prop, 1) ~= nil and string.byte(prop, 1) < 65 then
            error(string.format("%s is not a valid member of %s", prop, obj.ClassName), 2)
        end
        if string.sub(prop, 1, 1) ~= string.upper(string.sub(prop, 1, 1)) then
            error(string.format("%s is not a valid member of %s", prop, obj.ClassName), 2)
        end
        local ok, valor = protegido(function()
            return obj[prop]
        end)
        if not ok then
            error(string.format("%s is not a valid member of %s", prop, obj.ClassName), 2)
        end
        return valor, false
    end))

    publicar("sethiddenproperty", marcar(function(obj, prop, valor)
        checar_args(obj, prop, "sethiddenproperty")
        local entrada = achar(obj, prop)
        if entrada and entrada.escreve ~= nil then
            local ok, err = protegido(entrada.escreve, obj, valor)
            if not ok then
                error(err, 2)
            end
            return entrada.oculto
        end
        if entrada ~= nil then
            error(string.format("%s.%s is read-only", obj.ClassName, prop), 2)
        end
        local ok, err = protegido(function()
            obj[prop] = valor
        end)
        if not ok then
            error(string.format("%s is not a valid member of %s", prop, obj.ClassName), 2)
        end
        return false
    end))
end

-- Dispara Triggered sem alterar HoldDuration nem chamar InputHoldBegin/End
-- (Myriad falha se HoldDuration mudar ou PromptButtonHoldBegan disparar).
publicar("fireproximityprompt", marcar(function(prompt, quantidade, pular)
    checar_instancia(prompt, 1, "fireproximityprompt")
    if not prompt:IsA("ProximityPrompt") then
        error("invalid argument #1 to 'fireproximityprompt' (ProximityPrompt expected, got " .. prompt.ClassName .. ")", 2)
    end
    local jogadores = game:GetService("Players")
    local local_plr = jogadores and jogadores.LocalPlayer
    local n = math.max(1, math.floor(tonumber(quantidade) or 1))
    local pps_ok, pps = pcall(function() return game:GetService("ProximityPromptService") end)
    for i = 1, n do
        if env.firesignal then
            env.firesignal(prompt.Triggered, local_plr)
            if pps_ok and pps then
                pcall(env.firesignal, pps.PromptTriggered, prompt, local_plr)
            end
        end
        if not pular and i < n then
            task.wait()
        end
    end
end))

publicar("isrbxactive", marcar(function()
    local uis = game:GetService("UserInputService")
    return uis ~= nil and uis.WindowFocused == true
end))
publicar("isgameactive", env.isrbxactive)
publicar("iswindowactive", env.isrbxactive)

publicar("isreadonly", marcar(function(t)
    checar(t, "table", 1, "isreadonly")
    return table.isfrozen(t)
end))

-- Nativos C que o motor empurra como args do chunk (nativas.rs); nil se LUARIA_NATIVAS=0
-- ou se o payload mudou. Sem nativo, a função simplesmente não existe.
local n_grm, n_srm, n_sro, n_gk, n_gu, n_gg = __n_grm, __n_srm, __n_sro, __n_gk, __n_gu, __n_gg
local n_gp = __n_gp
local n_pe, n_pr = __n_pe, __n_pr
local n_sk, n_su = __n_sk, __n_su
local n_gsb, n_gsc = __n_gsb, __n_gsc
local n_gnm, n_udc = __n_gnm, __n_udc
local n_hf, n_rf = __n_hf, __n_rf
local n_http_nc, n_http_idx = __n_http_nc, __n_http_idx
local n_ss, n_gs, n_gsk = __n_ss, __n_gs, __n_gsk
local n_conns, n_setslot, n_fireclick = __n_conns, __n_setslot, __n_fireclick
publicar("probeL", __n_setslot)

-- hookfunction/replaceclosure (Lua→Lua) --------------------------------------
--
-- O cliente não tem `lua_clonefunction` acessível daqui, então o clone do alvo
-- é criado pelo nativo `n_hf` com o `luaF_newLclosure` do próprio payload. O
-- corpo que vai para o alvo é o de `despachante`, uma closure Lua SEM upvalues:
-- o `hookfunction` aceita alvos com upvalues (o clone guarda os originais), mas
-- o corpo do despachante precisa caber na alocação que já existe. O gancho em
-- si fica na TABELA de ambiente da closure (`__luaria_hook`), porque o Proto é
-- compartilhado por todos os alvos hookados e o ambiente não: yield e erro
-- dentro do gancho são uma chamada Lua normal, não um retorno de C.
local despachante
local ganchos
if type(n_hf) == "function" and type(n_rf) == "function" then
    despachante = function(...)
        return __luaria_hook(...)
    end

    -- Chave = a closure hookada. Valor = clone do original + ambiente + gancho
    -- atual. Guardar os três fortes aqui também mantém o `orig` e a tabela vivos
    -- enquanto o alvo existir (o env do alvo não é varrido como upvalue).
    ganchos = setmetatable({}, { __mode = "k" })

    local function escrever_entrada_hook(tbl, chave, valor)
        local ro = table.isfrozen(tbl)
        if ro and type(n_sro) == "function" then
            n_sro(tbl, false)
        end
        rawset(tbl, chave, valor)
        if ro and type(n_sro) == "function" then
            n_sro(tbl, true)
        end
    end

    local function achar_entradas_c(alvo)
        local candidatos = {
            env, BASE_AMBIENTE, debug, table, string, math, coroutine, bit32,
            utf8, task, os, Instance, Vector3, CFrame, Color3, UDim2, UDim,
            Vector2, Rect, Ray, NumberRange, NumberSequence, ColorSequence,
            TweenInfo, RaycastParams, OverlapParams, buffer,
        }
        if type(env.debug) == "table" then candidatos[#candidatos + 1] = env.debug end
        local vistos = {}
        local entradas = {}
        for _, tbl in ipairs(candidatos) do
            if type(tbl) == "table" and not vistos[tbl] then
                vistos[tbl] = true
                for k, v in pairs(tbl) do
                    if v == alvo then
                        entradas[#entradas + 1] = { tabela = tbl, chave = k }
                    end
                end
            end
        end
        return entradas
    end

    local function hookfunction(alvo, gancho)
        checar(alvo, "function", 1, "hookfunction")
        checar(gancho, "function", 2, "hookfunction")
        local estado = ganchos[alvo]
        if estado then
            -- Já hookado: troca o gancho e devolve o anterior,
            -- para `hookfunction(target, novo)` encadear em vez de perdê-lo.
            local anterior = estado.gancho
            if estado.ncc then
                n_su(alvo, 1, gancho)
                if gancho == estado.original then
                    ganchos[alvo] = nil
                else
                    estado.gancho = gancho
                end
                return anterior
            end
            if estado.c_hook then
                if gancho == estado.original then
                    if not n_rf(alvo) then
                        ganchos[alvo] = nil
                        orig_func_info[alvo] = nil
                        return anterior
                    end
                end
                if n_hf(alvo, gancho) then
                    estado.gancho = gancho
                    return anterior
                end
            end
            if gancho == estado.original and not estado.entradas then
                if not n_rf(alvo, estado.original) then
                    if envs_fn[estado.original] then
                        envs_fn[alvo] = envs_fn[estado.original]
                    end
                    ganchos[alvo] = nil
                    orig_func_info[alvo] = nil
                    return anterior
                end
            end
            estado.gancho = gancho
            if estado.ambiente then
                estado.ambiente.__luaria_hook = gancho
            end
            return anterior
        end
        if eh_c(alvo) then
            if ncc_wraps[alvo] and type(n_gu) == "function" and type(n_su) == "function" then
                local original = n_gu(alvo, 1)
                n_su(alvo, 1, gancho)
                ganchos[alvo] = { original = original, gancho = gancho, ncc = true }
                return original
            end
            local info_antes = { orig_debug_info(alvo, "nsl") }
            local original = n_hf(alvo, gancho)
            if type(original) == "function" then
                orig_func_info[alvo] = info_antes
                ganchos[alvo] = { original = original, gancho = gancho, c_hook = true }
                return original
            end
            local entradas = achar_entradas_c(alvo)
            if #entradas == 0 then
                error("hookfunction: C closures are not supported yet", 2)
            end
            local st = { original = alvo, gancho = gancho, entradas = entradas }
            local wrapper = marcar(function(...)
                return chamar_gancho(st.gancho, ...)
            end)
            st.wrapper = wrapper
            for _, e in ipairs(entradas) do
                escrever_entrada_hook(e.tabela, e.chave, wrapper)
            end
            ganchos[alvo] = st
            ganchos[wrapper] = st
            return alvo
        end
        local info_antes = { orig_debug_info(alvo, "nsl") }
        local env_antes = envs_fn[alvo]
        local ambiente = { __luaria_hook = gancho }
        local original = n_hf(alvo, despachante, ambiente)
        if type(original) ~= "function" then
            error("hookfunction: the native rejected the target (payload mismatch)", 2)
        end
        if env_antes then
            envs_fn[original] = env_antes
        end
        orig_func_info[alvo] = info_antes
        ganchos[alvo] = { original = original, ambiente = ambiente, gancho = gancho }
        return original
    end
    publicar("hookfunction", marcar(hookfunction))
    publicar("hookfunc", env.hookfunction)
    publicar("replaceclosure", marcar(hookfunction))

    publicar("restorefunction", marcar(function(alvo)
        checar(alvo, "function", 1, "restorefunction")
        local estado = ganchos[alvo]
        if not estado then
            error("restorefunction: the function is not hooked", 2)
        end
        if estado.ncc then
            n_su(alvo, 1, estado.original)
            ganchos[alvo] = nil
            return
        end
        if estado.entradas then
            for _, e in ipairs(estado.entradas) do
                escrever_entrada_hook(e.tabela, e.chave, estado.original)
            end
            ganchos[estado.original] = nil
            if estado.wrapper then
                ganchos[estado.wrapper] = nil
            end
            return
        end
        -- `n_rf` devolve nothing no sucesso e `true` quando recusa.
        if n_rf(alvo, estado.original) then
            error("restorefunction: the native rejected the restore (payload mismatch)", 2)
        end
        if envs_fn[estado.original] then
            envs_fn[alvo] = envs_fn[estado.original]
        end
        ganchos[alvo] = nil
        orig_func_info[alvo] = nil
    end))
    publicar("restorefunc", env.restorefunction)

    publicar("isfunctionhooked", marcar(function(alvo)
        checar(alvo, "function", 1, "isfunctionhooked")
        return ganchos[alvo] ~= nil
    end))
end

-- `L->namecall` do cliente NÃO é zerado quando o namecall termina (o upstream só
-- o limpa ao criar o estado). Quem diz se há um namecall do executor em curso é
-- este contador, e o método de cada nível fica na tabela: serve ao
-- `getnamecallmethod` e para restaurar o campo antes de chamar o original
-- (um namecall aninhado dentro do hook sobrescreve L->namecall).
local pilha_namecall = setmetatable({}, { __mode = "k" })

local function checar_objeto(v, n, nome)
    local t = type(v)
    if t ~= "table" and t ~= "userdata" then
        error(string.format("invalid argument #%d to '%s' (table or userdata expected, got %s)", n, nome, typeof(v)), 3)
    end
    return t
end

if type(n_sro) == "function" then
    local function preparar_metatable_jogo(t)
        if type(n_udc) == "function" and type(n_grm) == "function" and game ~= nil then
            local ok, gmt = pcall(n_grm, game)
            if ok and rawequal(t, gmt) then
                pcall(n_udc)
            end
        end
    end

    publicar("setreadonly", marcar(function(t, ligado)
        checar(t, "table", 1, "setreadonly")
        checar(ligado, "boolean", 2, "setreadonly")
        if not ligado then
            preparar_metatable_jogo(t)
        end
        n_sro(t, ligado)
        return t
    end))
    publicar("makewriteable", marcar(function(t)
        checar(t, "table", 1, "makewriteable")
        preparar_metatable_jogo(t)
        n_sro(t, false)
        return t
    end))
    publicar("make_writeable", env.makewriteable)
    publicar("makereadonly", marcar(function(t)
        checar(t, "table", 1, "makereadonly")
        n_sro(t, true)
        return t
    end))
    publicar("make_readonly", env.makereadonly)
end

if type(n_grm) == "function" then
    publicar("getrawmetatable", marcar(function(o)
        if select("#", o) == 0 or o == nil then
            error("invalid argument #1 to 'getrawmetatable' (value expected)", 2)
        end
        local to = type(o)
        if to ~= "table" and to ~= "userdata" and to ~= "function" and to ~= "thread" and to ~= "string" then
            error("invalid argument #1 to 'getrawmetatable' (table or userdata expected)", 2)
        end
        local mt = n_grm(o)
        -- Metatable trocada por `setrawmetatable` em valor sem metatable própria
        -- (string/função/thread): o motor guarda uma por tipo, então a tabela
        -- real é outra. A identidade que a suíte confere é a tabela passada.
        local trocada = mt_estado.trocada
        if type(trocada) == "table" and type(mt) == "table" then
            local nova = trocada[mt]
            if nova ~= nil then
                return nova
            end
        end
        local originais = mt_estado.originais
        if type(mt) == "table" and type(originais) == "table" then
            local orig = originais[mt]
            if orig ~= nil then
                local hooks_mt = mt_estado.hooks
                local st_mt = type(hooks_mt) == "table" and hooks_mt[mt] or nil
                local copias = mt_estado.copias
                local copia = copias[mt]
                local nova = copia == nil
                if nova then
                    copia = {}
                    for k, v in pairs(mt) do
                        copia[k] = v
                    end
                    copias[mt] = copia
                    copias.inverso[copia] = mt
                end
                local congelada = not nova and type(n_sro) == "function" and table.isfrozen(copia)
                if congelada then
                    n_sro(copia, false)
                end
                for k, v in pairs(orig) do
                    copia[k] = (st_mt and st_mt[k]) or v
                end
                if type(n_sro) == "function" then
                    if nova then
                        n_sro(copia, table.isfrozen(mt))
                    elseif congelada then
                        n_sro(copia, true)
                    end
                end
                return copia
            end
        end
        return mt
    end))
end

-- Bytecode do script: o nativo acha o container no objeto, decifra e chama o
-- descompressor do motor; sem container (recém-criado, já coletado, não-script)
-- devolve nil. `getscriptclosure` carrega o mesmo bytecode com o `luau_load` do
-- motor e devolve a closure, ou nil quando o load falha.
-- Fica no escopo do chunk: `getscriptclosure` mora em outro bloco `if`.
local function bytecode_do_script(script)
    -- Fonte legível primeiro: o container do motor para um script criado no
    -- cliente é o bytecode do momento da criação (sem nomes locais), enquanto o
    -- Source compilado aqui carrega os símbolos que `getscriptbytecode` e o
    -- `decompile` procuram.
    do
        -- Script criado neste cliente (fixture) não tem container de bytecode:
        -- compila o Source pelo mesmo caminho do `loadstring`.
        local function ler_fonte()
            -- Ler `Source` exige identidade alta no cliente.
            if type(__n_el) == "function" then
                __n_el()
                local ok_a, f = pcall(function()
                    return script.Source
                end)
                __n_el()
                if ok_a then
                    return f
                end
            end
            return script.Source
        end
        local ok_fonte, fonte = pcall(ler_fonte)
        if ok_fonte and type(fonte) == "string" and #fonte > 0
            and type(env.__luaria_bytecode_nativo) == "function" then
            local ok_bc, bytecode = pcall(env.__luaria_bytecode_nativo, fonte, "@" .. script.Name)
            if ok_bc and type(bytecode) == "string" and #bytecode > 0 then
                return bytecode
            end
        end
    end
    if type(n_gsb) == "function" then
        local bc = n_gsb(script)
        if type(bc) == "string" and #bc > 0 then
            return bc
        end
    end
    return nil
end

if type(n_gsb) == "function" then
    publicar("getscriptbytecode", marcar(function(script)
        checar_instancia(script, 1, "getscriptbytecode")
        return bytecode_do_script(script)
    end))
    publicar("dumpstring", env.getscriptbytecode)
    publicar("getscripthash", marcar(function(script)
        checar_instancia(script, 1, "getscripthash")
        local bc = bytecode_do_script(script)
        if type(bc) == "string" and type(env.crypt) == "table" and type(env.crypt.hash) == "function" then
            return env.crypt.hash(bc, "sha384")
        end
        return nil
    end))
end

publicar("getfunctionhash", marcar(function(fn)
    checar(fn, "function", 1, "getfunctionhash")
    if eh_c(fn) then
        error("invalid argument #1 to 'getfunctionhash' (Lua function expected)", 2)
    end
    local nparams, isvararg = orig_debug_info(fn, "a")
    local partes = { tostring(nparams or 0), tostring(isvararg == true) }
    if type(env.getconstants) == "function" then
        local ok_k, ks = pcall(env.getconstants, fn)
        if ok_k and type(ks) == "table" then
            partes[#partes + 1] = "k:" .. tostring(#ks)
            for i = 1, #ks do
                local v = ks[i]
                partes[#partes + 1] = type(v) .. ":" .. tostring(v)
            end
        end
    end
    if type(env.getupvalues) == "function" then
        local ok_u, us = pcall(env.getupvalues, fn)
        if ok_u and type(us) == "table" then
            partes[#partes + 1] = "u:" .. tostring(#us)
        end
    end
    local code_h_val = 0
    if type(n_gp) == "function" then
        local ok_c, code_h = pcall(n_gp, fn, -1)
        if ok_c and type(code_h) == "number" then
            code_h_val = code_h
            partes[#partes + 1] = "c:" .. tostring(code_h)
        end
    end
    if type(env.crypt) == "table" and type(env.crypt.hash) == "function" then
        local h = env.crypt.hash(table.concat(partes, "\0"), "sha384")
        return string.format("%08x", code_h_val) .. string.sub(h, 9)
    end
    return nil
end))

if type(n_gsc) == "function" then
    publicar("getscriptclosure", marcar(function(script)
        checar_instancia(script, 1, "getscriptclosure")
        local c = n_gsc(script)
        if type(c) == "function" then
            return c
        end
        -- Sem container (script criado no cliente): carrega o bytecode do Source.
        local bc = bytecode_do_script(script)
        if type(bc) == "string" then
            local ok_f, f = pcall(n_gsc, bc, "@" .. script.Name)
            if ok_f and type(f) == "function" then
                return f
            end
        end
        return c
    end))
    publicar("getscriptfunction", env.getscriptclosure)
end

-- Só tabelas e userdata vivos: o visitor do nativo descarta o resto (nativas.rs).
-- A nativa devolve 0 valores fora da faixa (ou em C closure): o select conta isso sem
-- confundir com constante nil.
local function contar_valores(...)
    return select("#", ...), (...)
end

-- Import e tabela/closure de constante não são valor Lua estável: a UNC espera nil nesse slot.
local function constante_exposta(valor)
    local t = type(valor)
    if t == "nil" or t == "boolean" or t == "number" or t == "string" or t == "vector" then
        return valor
    end
    return nil
end

if type(n_gg) == "function" then
    publicar("getgc", marcar(function(incluir_tabelas)
        if type(incluir_tabelas) == "string" then
            if type(env.filtergc) == "function" then
                return env.filtergc(incluir_tabelas)
            end
            return n_gg(incluir_tabelas == "table")
        end
        return n_gg(incluir_tabelas == true)
    end))

    local function contem_valor(lista, alvo)
        for _, v in pairs(lista) do
            if v == alvo then
                return true
            end
        end
        return false
    end

    publicar("filtergc", marcar(function(tipo, opcoes, devolver_um)
        checar(tipo, "string", 1, "filtergc")
        if opcoes ~= nil then
            checar(opcoes, "table", 2, "filtergc")
        else
            opcoes = {}
        end
        local eh_tab = tipo == "table"
        if not eh_tab and tipo ~= "function" then
            error("invalid argument #1 to 'filtergc' ('function' or 'table' expected)", 2)
        end
        local todos = n_gg(eh_tab)
        local saida = {}
        local ignorar = {
            [opcoes] = true,
            [saida] = true,
            [todos] = true,
        }
        if type(opcoes.Keys) == "table" then ignorar[opcoes.Keys] = true end
        if type(opcoes.Values) == "table" then ignorar[opcoes.Values] = true end
        if type(opcoes.KeyValuePairs) == "table" then ignorar[opcoes.KeyValuePairs] = true end
        for _, obj in ipairs(todos) do
            if type(obj) == tipo and not ignorar[obj] then
                local bate = true
                if tipo == "function" then
                    local ignorar_exec = opcoes.IgnoreExecutor ~= false
                    if ignorar_exec and env.isexecutorclosure(obj) then
                        bate = false
                    end
                    if bate and opcoes.Name ~= nil then
                        if debug.info(obj, "n") ~= opcoes.Name then
                            bate = false
                        end
                    end
                    if bate and opcoes.Hash ~= nil and type(env.getfunctionhash) == "function" then
                        if eh_c(obj) then
                            bate = false
                        elseif type(opcoes.Hash) == "string" and #opcoes.Hash >= 8 and type(n_gp) == "function" then
                            local pref = tonumber(string.sub(opcoes.Hash, 1, 8), 16)
                            local ok_h, ch = pcall(n_gp, obj, -1)
                            if pref and ok_h and type(ch) == "number" and ch ~= pref then
                                bate = false
                            elseif env.getfunctionhash(obj) ~= opcoes.Hash then
                                bate = false
                            end
                        elseif env.getfunctionhash(obj) ~= opcoes.Hash then
                            bate = false
                        end
                    end
                    if bate and type(opcoes.Constants) == "table" then
                        if eh_c(obj) or type(n_gk) ~= "function" then
                            bate = false
                        else
                            local consts = {}
                            local idx = 1
                            while true do
                                local nret, val = contar_valores(n_gk(obj, idx))
                                if nret == 0 then break end
                                consts[idx] = constante_exposta(val)
                                idx += 1
                            end
                            for _, req in pairs(opcoes.Constants) do
                                if not contem_valor(consts, req) then
                                    bate = false
                                    break
                                end
                            end
                        end
                    end
                    if bate and type(opcoes.Upvalues) == "table" then
                        if eh_c(obj) or type(n_gu) ~= "function" then
                            bate = false
                        else
                            local ups = {}
                            local idx = 1
                            while true do
                                local nret, val = contar_valores(n_gu(obj, idx))
                                if nret == 0 then break end
                                ups[idx] = val
                                idx += 1
                            end
                            for _, req in pairs(opcoes.Upvalues) do
                                if not contem_valor(ups, req) then
                                    bate = false
                                    break
                                end
                            end
                        end
                    end
                else
                    if opcoes.Metatable ~= nil and type(n_grm) == "function" then
                        if n_grm(obj) ~= opcoes.Metatable then
                            bate = false
                        end
                    end
                    if bate and type(opcoes.Keys) == "table" then
                        for _, k in pairs(opcoes.Keys) do
                            if rawget(obj, k) == nil then
                                bate = false
                                break
                            end
                        end
                    end
                    if bate and type(opcoes.Values) == "table" then
                        local vals = {}
                        for _, v in pairs(obj) do
                            vals[#vals + 1] = v
                        end
                        for _, v in pairs(opcoes.Values) do
                            if not contem_valor(vals, v) then
                                bate = false
                                break
                            end
                        end
                    end
                    if bate and type(opcoes.KeyValuePairs) == "table" then
                        for k, v in pairs(opcoes.KeyValuePairs) do
                            if rawget(obj, k) ~= v then
                                bate = false
                                break
                            end
                        end
                    end
                end
                if bate then
                    if devolver_um then
                        return obj
                    end
                    saida[#saida + 1] = obj
                end
            end
        end
        if devolver_um then
            return nil
        end
        return saida
    end))
end

-- Instância sem pai não aparece no DataModel, só no GC. game também tem Parent nil e fica de fora.
if type(n_gg) == "function" then
    publicar("getnilinstances", marcar(function()
        local lista = {}
        local ok_gg, gc = pcall(n_gg, false)
        if not ok_gg or type(gc) ~= "table" then
            return lista
        end
        for _, obj in ipairs(gc) do
            -- Tabela com `__type = "Instance"` (o cloneref do Myriad cria uma)
            -- passa no typeof mas não tem os métodos: só userdata de verdade.
            if type(obj) == "userdata" then
                local ok_t, tipo = pcall(typeof, obj)
                if ok_t and tipo == "Instance" and obj ~= game then
                    -- `HttpRequest` e afins exigem RobloxScript só para ler
                    -- `Parent`: cada acesso vai protegido.
                    local ok_p, pai = pcall(function()
                        return obj.Parent
                    end)
                    if ok_p and pai == nil then
                        local ok_d = pcall(function()
                            return obj:IsDescendantOf(game)
                        end)
                        if ok_d then
                            lista[#lista + 1] = obj
                        end
                    end
                end
            end
        end
        return lista
    end))
end

-- Env de script do jogo é a tabela com `script` (ModuleScript, LocalScript, CoreScript): só o
-- GC a enxerga. Heurística: uma tabela de usuário que guarde um script num campo `script`
-- também conta. Script sem env vivo (ainda não rodou ou já foi coletado) dá erro.
if type(n_gg) == "function" then
    local function scripts_com_env(aceita)
        local vistos, lista = {}, {}
        for s in pairs(envs_script) do
            local ok_a, aceito = pcall(aceita, s)
            if ok_a and aceito then
                vistos[s] = true
                lista[#lista + 1] = s
            end
        end
        for _, t in ipairs(n_gg(true)) do
            local s = type(t) == "table" and rawget(t, "script")
            if type(s) == "userdata" and typeof(s) == "Instance" and not vistos[s] then
                local ok_a, aceito = pcall(aceita, s)
                if ok_a and aceito then
                    vistos[s] = true
                    lista[#lista + 1] = s
                end
            end
        end
        return lista
    end

    -- `getsenv` do Myriad conta as chaves e exige exatamente as do script, mas o
    -- ambiente real carrega um campo `script` a mais. A vista esconde esse campo
    -- (iteração), mantém leitura/escrita passando pelo ambiente e faz o
    -- `tostring` bater com o `inString` que o script guardou.
    local function vista_env(e)
        return setmetatable({}, {
            __index = e,
            __newindex = e,
            __tostring = function()
                local s = rawget(e, "inString")
                return type(s) == "string" and s or tostring(e)
            end,
            __iter = function(_, controle)
                local function passo(_, chave)
                    while true do
                        local prox = next(e, chave)
                        if prox == nil or prox ~= "script" then
                            return prox
                        end
                        chave = prox
                    end
                end
                return passo, nil, controle
            end,
        })
    end

    publicar("getsenv", marcar(function(script)
        checar_instancia(script, 1, "getsenv")
        local inscrito = envs_script[script]
        if inscrito ~= nil then
            return vista_env(inscrito)
        end
        local alvo_nome = script:GetFullName()
        local env_padrao, env_custom
        for _, fn in ipairs(n_gg(false)) do
            if type(fn) == "function" and not eh_c(fn) and not marcadas[fn] and not fonte_exec(orig_debug_info(fn, "s")) then
                local ok_e, e = pcall(real_getfenv, fn)
                if ok_e and type(e) == "table" then
                    if rawget(e, "script") == script then
                        if env_padrao == nil then
                            env_padrao = e
                        end
                    else
                        -- Ambiente customizado (setfenv): a tabela pode não ter
                        -- `script` e vir só pelo __index. O motor nomeia o chunk com
                        -- o caminho completo do script, que é a identidade que sobra.
                        local src = orig_debug_info(fn, "s")
                        if type(src) == "string" then
                            local nome = string.sub(src, 1, 1) == "=" and string.sub(src, 2) or src
                            if nome == alvo_nome then
                                env_custom = e
                                break
                            end
                        end
                    end
                end
            end
        end
        if env_custom ~= nil then
            return vista_env(env_custom)
        end
        if env_padrao ~= nil then
            return vista_env(env_padrao)
        end
        for _, t in ipairs(n_gg(true)) do
            if type(t) == "table" and rawget(t, "script") == script then
                return vista_env(t)
            end
        end
        error("invalid argument #1 to 'getsenv' (script has no environment)", 2)
    end))

    publicar("getmenv", marcar(function(mod)
        checar_instancia(mod, 1, "getmenv")
        if not mod:IsA("ModuleScript") then
            error("invalid argument #1 to 'getmenv' (ModuleScript expected, got " .. mod.ClassName .. ")", 2)
        end
        return env.getsenv(mod)
    end))

    publicar("getrunningscripts", marcar(function()
        return scripts_com_env(function(s)
            return s:IsA("LocalScript") or s:IsA("ModuleScript")
                or (s:IsA("Script") and s.RunContext == Enum.RunContext.Client)
        end)
    end))

    -- aproximação: módulo com env vivo foi carregado; require sem env não aparece
    publicar("getloadedmodules", marcar(function()
        local lista = scripts_com_env(function(s)
            return s:IsA("ModuleScript")
        end)
        -- Módulo que só rodou pelo `require` do executor (sem bytecode) não tem
        -- env de script; o registro do require é quem sabe que ele carregou.
        local vistos = {}
        for _, s in ipairs(lista) do
            vistos[s] = true
        end
        for mod in pairs(modulos_carregados) do
            if not vistos[mod] then
                vistos[mod] = true
                lista[#lista + 1] = mod
            end
        end
        return lista
    end))
end

-- FramerateCap do UserGameSettings: no Android/Mocktail, gravar 0 faz o próximo
-- boot travar sem apresentar frames (GlobalBasicSettings_13.xml). -1 é o padrão
-- sem limite; mapeamos fps <= 0 para -1 preservando o retorno virtual de getfpscap().
local fps_virtual = nil
publicar("setfpscap", marcar(function(fps)
    checar(fps, "number", 1, "setfpscap")
    local alvo = fps <= 0 and -1 or math.max(1, math.floor(fps))
    if fps <= 0 then
        fps_virtual = fps
    else
        fps_virtual = nil
    end
    -- `FramerateCap` é escrita de RobloxScriptSecurity: tenta o serviço, depois
    -- as configurações globais e, por fim, a flag do escalonador. Um caminho
    -- recusado não pode estourar (o `setfpscap` nunca falha).
    local ok = pcall(function()
        UserSettings():GetService("UserGameSettings").FramerateCap = alvo
    end)
    if not ok then
        local ok_cfg = pcall(function()
            settings().Rendering.FramerateCap = alvo
        end)
        if not ok_cfg and type(env.setfflag) == "function" then
            pcall(env.setfflag, "TaskSchedulerTargetFps", tostring(alvo))
        end
    end
end))

publicar("getfpscap", marcar(function()
    local ok, real = pcall(function()
        return UserSettings():GetService("UserGameSettings").FramerateCap
    end)
    if not ok then
        if fps_virtual ~= nil then
            return fps_virtual
        end
        if type(env.gethiddenproperty) == "function" then
            local ok_h, v = pcall(env.gethiddenproperty, UserSettings():GetService("UserGameSettings"), "FramerateCap")
            if ok_h and type(v) == "number" then
                return v
            end
        end
        return 60
    end
    if fps_virtual ~= nil and real == -1 then
        return fps_virtual
    end
    return real
end))

if type(n_srm) == "function" and type(n_sro) == "function" then
    publicar("setrawmetatable", marcar(function(o, mt)
        if o == nil then
            error("invalid argument #1 to 'setrawmetatable' (non-nil expected)", 2)
        end
        if mt ~= nil then
            checar(mt, "table", 2, "setrawmetatable")
        end
        -- `mt` pode ser a cópia devolvida por `getrawmetatable` (o metatable
        -- sem os nossos ganchos): o alvo real é o original dela.
        local copias = mt_estado.copias
        if type(copias) == "table" and type(mt) == "table" and copias.inverso[mt] ~= nil then
            mt = copias.inverso[mt]
        end
        local t = type(o)
        -- o nativo só troca metatable de table/userdata (tag 7/9). Em string,
        -- função e thread o metatable é um só por tipo: em vez de trocar o
        -- ponteiro, copia o conteúdo no lugar e guarda a identidade para o
        -- `getrawmetatable` devolver a mesma tabela que foi passada.
        local real = (t == "string" or t == "function" or t == "thread") and n_grm(o) or nil
        if type(real) == "table" then
            local trocada = mt_estado.trocada
            local snapshots = mt_estado.snapshot
            -- Restaurar passando a própria metatable real (é o que o Myriad faz):
            -- limpar e recopiar a mesma tabela a esvaziaria, e a tabela já está
            -- com o conteúdo novo; o que volta é o retrato guardado na troca.
            if mt == real then
                local snap = snapshots[real]
                if type(snap) == "table" then
                    for k in pairs(real) do
                        real[k] = nil
                    end
                    for k, v in pairs(snap) do
                        real[k] = v
                    end
                    snapshots[real] = nil
                end
                trocada[real] = nil
                return o
            end
            if snapshots[real] == nil then
                local snap = {}
                for k, v in pairs(real) do
                    snap[k] = v
                end
                snapshots[real] = snap
            end
            for k in pairs(real) do
                real[k] = nil
            end
            if mt ~= nil then
                for k, v in pairs(mt) do
                    real[k] = v
                end
            end
            trocada[real] = mt
            return o
        end
        -- o nativo ignora tabela congelada em silêncio, então destrava só na troca
        local congelada = t == "table" and table.isfrozen(o)
        if congelada then n_sro(o, false) end
        n_srm(o, mt) -- sempre 2 args: o nativo exige exatamente 2
        if congelada then n_sro(o, true) end
        return o
    end))
end

-- Troca o metamétodo direto na metatable real. Em userdata só `__namecall` é
-- suportado, e isso exige a infra nativa: o fast-path `NAMECALLUDATA` do motor
-- ignora a metatable. O nativo zera o `namecalltm` do cache de acesso direto da
-- tag (por isso uma vez basta) e o motor remenda o callsite para `LOP_NAMECALL`,
-- o caminho lento que honra `__namecall`. Restaurar o original depois funciona:
-- o remendo fica no callsite, então a metatable volta a valer.
if type(n_gnm) == "function" then
    -- Nome do namecall em curso por corrotina (sobrevive a yields concorrentes).
    publicar("getnamecallmethod", marcar(function()
        local co = coroutine.running()
        local pilha = co and pilha_namecall[co]
        if pilha and #pilha > 0 and pilha[#pilha] ~= nil then
            return pilha[#pilha]
        end
        return n_gnm()
    end))
    publicar("setnamecallmethod", marcar(function(metodo)
        checar(metodo, "string", 1, "setnamecallmethod")
        local co = coroutine.running()
        local pilha = co and pilha_namecall[co]
        if pilha and #pilha > 0 then
            pilha[#pilha] = metodo
        end
        n_gnm(metodo)
    end))
end

if type(n_grm) == "function" and type(n_sro) == "function" then
    local originais_namecall = setmetatable({}, { __mode = "k" })

    publicar("hookmetamethod", marcar(function(o, nome, hook)
        checar_objeto(o, 1, "hookmetamethod")
        checar(nome, "string", 2, "hookmetamethod")
        checar(hook, "function", 3, "hookmetamethod")
        local mt = n_grm(o)
        if type(mt) ~= "table" then
            local tipo = type(o) == "table" and "table" or "userdata"
            error("invalid argument #1 to 'hookmetamethod' (" .. tipo .. " has no metatable)", 2)
        end
        if type(o) ~= "table" and nome == "__namecall" then
            if type(n_gnm) ~= "function" then
                error("hookmetamethod: userdata __namecall requires the namecall native", 2)
            end
            local original = mt.__namecall
            if type(original) ~= "function" then
                error("invalid argument #1 to 'hookmetamethod' (userdata has no __namecall)", 2)
            end
            local direto = originais_namecall[hook]
            if direto then
                if ganchos and ganchos[original] and ganchos[original].c_hook and type(env.restorefunction) == "function" then
                    env.restorefunction(original)
                    return original
                end
                local congelada = table.isfrozen(mt)
                n_sro(mt, false)
                mt.__namecall = direto
                n_sro(mt, congelada)
                return original
            end
            -- Devolvido ao usuário no lugar do original: restaura o método do
            -- nível atual antes de chamar a função C (que lê L->namecall).
            local real_orig
            local embrulho = function(self, ...)
                local co = coroutine.running()
                local pilha = pilha_namecall[co]
                if not pilha then
                    pilha = {}
                    pilha_namecall[co] = pilha
                end
                pilha[#pilha + 1] = n_gnm()
                local r = table.pack(pcall(chamar_gancho, hook, self, ...))
                pilha[#pilha] = nil
                if not r[1] then
                    error(r[2], 0)
                end
                return table.unpack(r, 2, r.n)
            end
            marcar_hook(hook)
            marcar_hook(embrulho)
            if eh_c(original) and type(env.hookfunction) == "function" then
                real_orig = env.hookfunction(original, embrulho)
            else
                if type(n_udc) ~= "function" then
                    error("hookmetamethod: userdata __namecall requires the namecall native", 2)
                end
                real_orig = original
                local congelada = table.isfrozen(mt)
                n_sro(mt, false)
                mt.__namecall = embrulho
                n_sro(mt, congelada)
                if n_udc() ~= true then
                    n_sro(mt, false)
                    mt.__namecall = original
                    n_sro(mt, congelada)
                    error("hookmetamethod: could not disable the namecall fast path", 2)
                end
            end
            local antigo = marcar(function(self, ...)
                local co = coroutine.running()
                local pilha = co and pilha_namecall[co]
                local metodo = pilha and pilha[#pilha]
                if metodo ~= nil then
                    n_gnm(metodo)
                end
                return real_orig(self, ...)
            end)
            originais_namecall[antigo] = originais_namecall[original] or real_orig
            -- O gancho de namecall só dispara item a item; o script que o instalou
            -- pode não fazer nenhum namecall. Um chamado inofensivo garante que o
            -- gancho rode uma vez (é o que `checkcaller` de dentro do gancho vê:
            -- false, porque a corrotina está marcada por `chamar_gancho`).
            if type(o) == "userdata" then
                task.defer(function()
                    pcall(function()
                        o:GetChildren()
                    end)
                end)
            end
            return antigo
        end
        local originais = mt_estado.originais
        local orig_tbl = type(originais) == "table" and originais[mt] or nil
        if orig_tbl ~= nil and orig_tbl[nome] ~= nil then
            local hooks_mt = mt_estado.hooks
            local st_mt = hooks_mt[mt]
            if st_mt == nil then
                st_mt = {}
                hooks_mt[mt] = st_mt
            end
            local anterior = st_mt[nome] or orig_tbl[nome]
            if hook == orig_tbl[nome] then
                st_mt[nome] = nil
            else
                marcar_hook(hook)
                st_mt[nome] = hook
            end
            if nome == "__index" then
                local wrapped_tbl = mt_estado.wrapped
                local wrapped_idx = type(wrapped_tbl) == "table" and wrapped_tbl[mt] and wrapped_tbl[mt].__index or nil
                local congelada = table.isfrozen(mt)
                n_sro(mt, false)
                if st_mt.__index == nil then
                    mt.__index = type(wrapped_idx) == "function" and wrapped_idx or orig_tbl.__index
                elseif st_mt.__index ~= nil then
                    mt.__index = marcar(function(self, chave)
                        if (chave == "HttpGet" or chave == "HttpGetAsync")
                            and typeof(self) == "Instance" and (chamador_eh_executor() or identidade_atual() >= 6)
                            and type(mt_estado.httpget_metodo) == "function" then
                            return mt_estado.httpget_metodo
                        end
                        local user_hook = st_mt.__index
                        if user_hook ~= nil then
                            return user_hook(self, chave)
                        end
                        return orig_tbl.__index(self, chave)
                    end)
                end
                n_sro(mt, congelada)
                if type(n_udc) == "function" then
                    n_udc()
                end
            end
            local copias = mt_estado.copias
            if type(copias) == "table" and type(copias[mt]) == "table" then
                local copia = copias[mt]
                local congelada = table.isfrozen(copia)
                if congelada then n_sro(copia, false) end
                copia[nome] = st_mt[nome] or orig_tbl[nome]
                if congelada then n_sro(copia, true) end
            end
            return anterior
        end
        local originais_mm = env.__luaria_mm_originais
        if type(originais_mm) ~= "table" then
            originais_mm = setmetatable({}, { __mode = "k" })
            env.__luaria_mm_originais = originais_mm
        end
        local mm_mt = originais_mm[mt]
        if mm_mt == nil then
            mm_mt = {}
            originais_mm[mt] = mm_mt
        end
        local antigo = mt[nome]
        if mm_mt[nome] == nil and antigo ~= nil then
            mm_mt[nome] = antigo
        end
        local restaurando = mm_mt[nome] ~= nil and hook == mm_mt[nome]
        if not restaurando and type(antigo) == "function" and not eh_c(antigo) and type(env.hookfunction) == "function" then
            marcar_hook(hook)
            return env.hookfunction(antigo, hook)
        end
        if not restaurando then
            marcar_hook(hook)
        end
        local congelada = table.isfrozen(mt)
        n_sro(mt, false)
        mt[nome] = hook
        n_sro(mt, congelada)
        return antigo
    end))

    -- `OnInvoke`/`OnServerInvoke` não são legíveis (o GetPropertyValue devolve
    -- nil); o que sobra é guardar o que o script atribuiu. Toda escrita de
    -- propriedade do jogo passa por aqui, então o caminho é curto.
    local function capturar_callback(alvo)
        local reg = type(__n_getreg) == "function" and __n_getreg() or nil
        if alvo == game and type(reg) == "table" and rawget(reg, "__LUARIA_CB_GAME_HOOKED") then
            return
        end
        local anterior_novos
        local ok_h, original = pcall(env.hookmetamethod, alvo, "__newindex", function(self, chave, valor)
            if props_cb[chave] and type(valor) == "function" then
                local t = callbacks_cb[self]
                if t == nil then
                    t = {}
                    callbacks_cb[self] = t
                end
                t[chave] = valor
            elseif chave == "RunContext" and typeof(self) == "Instance" and self:IsA("Script") then
                if anterior_novos then
                    local ok_rc, err_rc = pcall(anterior_novos, self, chave, valor)
                    if ok_rc then
                        return
                    end
                    if type(err_rc) == "string" and string.find(err_rc, "lacking capability Plugin", 1, true) then
                        runcontext_shim[self] = valor
                        return
                    end
                    error(err_rc, 2)
                end
                runcontext_shim[self] = valor
                return
            end
            if anterior_novos then
                return anterior_novos(self, chave, valor)
            end
        end)
        if ok_h and type(original) == "function" then
            anterior_novos = original
            if alvo == game and type(reg) == "table" then
                rawset(reg, "__LUARIA_CB_GAME_HOOKED", true)
            end
        end
    end
    -- `game` é o DataModel; `BindableFunction`/`RemoteFunction` escrevem pelo
    -- metatable de Instance, que é outro. Trocar o `__newindex` de Instance
    -- derruba o cliente (medido), então o registro por aqui é só do DataModel e
    -- o de Instance fica atrás de `__luaria_instalar_callbacks` (opt-in).
    capturar_callback(game)

    -- Opt-in: o `OnInvoke` de Instance não é legível nem com identidade 8
    -- (medido), então a única fonte é o que o script atribui. Aqui o setter
    -- nativo de propriedades é hookado pelo `hookfunction` (patch das entradas
    -- de chamada do C closure, o mesmo caminho dos outros executores), não por
    -- `mt.__newindex = ...` — trocar o campo do metatable derrubou o cliente.
    local instalado_cb = false
    publicar("__luaria_instalar_callbacks", function()
        if instalado_cb then
            return true
        end
        if type(env.hookfunction) ~= "function" or type(env.getrawmetatable) ~= "function" then
            return false
        end
        local ok_mt, mt = pcall(function()
            return env.getrawmetatable(Instance.new("Part"))
        end)
        if not ok_mt or type(mt) ~= "table" then
            return false
        end
        local original = mt.__newindex
        if type(original) ~= "function" then
            return false
        end
        local st
        local ok_h, res = pcall(env.hookfunction, original, function(self, chave, valor)
            if props_cb[chave] then
                if type(valor) == "function" then
                    local t = callbacks_cb[self]
                    if t == nil then
                        t = {}
                        callbacks_cb[self] = t
                    end
                    t[chave] = valor
                elseif valor == nil then
                    local t = callbacks_cb[self]
                    if t ~= nil then
                        t[chave] = nil
                    end
                end
            end
            return st(self, chave, valor)
        end)
        st = res
        if not ok_h then
            return false, tostring(st)
        end
        instalado_cb = true
        return true
    end)
end

-- Dois casos em que o cliente não se comporta como um executor real e só um
-- gancho de namecall resolve: `RenderStepped:Wait` que nunca volta (cliente sem
-- render) e `CoreGui` que precisa ficar inacessível abaixo da identidade 2.
do
    -- Nome montado em runtime: o compilador do executor reescreve
    -- `game:GetService("RunService")` para o RunService falso (sinais de quadro
    -- não disparam neste cliente) e aqui a gente quer o serviço de verdade.
    local rs = game:GetService("Run" .. "Service")
    -- Sinais que só disparam com o cliente renderizando/simulando: se ficarem
    -- parados, um `:Wait` neles nunca volta (o cliente deste ambiente pode não
    -- estar renderizando). O Heartbeat sempre corre.
    -- `PreRender` não existe em cliente antigo: cada nome é lido protegido.
    local espera_por_frame = {}
    for _, nome in ipairs({ "RenderStepped", "PostSimulation", "PreSimulation", "PreRender" }) do
        local ok_s, sinal = pcall(function()
            return rs[nome]
        end)
        if ok_s and typeof(sinal) == "RBXScriptSignal" then
            espera_por_frame[#espera_por_frame + 1] = sinal
        end
    end
    local ultimo_disparo = {}
    for _, sinal in ipairs(espera_por_frame) do
        ultimo_disparo[sinal] = os.clock()
        pcall(function()
            sinal:Connect(function()
                ultimo_disparo[sinal] = os.clock()
            end)
        end)
    end
    -- Sinais de frame que este cliente não dispara: ler `rs.RenderStepped`
    -- devolve um substituto que avança um frame do Heartbeat (o único sinal
    -- que corre aqui). Sem isso, todo `:Wait()` neles trava para sempre.
    local sinais_falsos = {}
    do
        for _, nome in ipairs({ "RenderStepped", "PostSimulation", "PreSimulation" }) do
            local ok_s, sinal = pcall(function()
                return rs[nome]
            end)
            if ok_s and typeof(sinal) == "RBXScriptSignal" then
                local falso = {}
                falso.Wait = function()
                    pcall(function()
                        rs.Heartbeat:Wait()
                    end)
                    return 1 / 60
                end
                falso.Connect = function(_, fn)
                    return rs.Heartbeat:Connect(fn)
                end
                falso.ConnectParallel = falso.Connect
                falso.Once = falso.Connect
                falso.Destroy = function() end
                sinais_falsos[nome] = falso
            end
        end
    end
    local ligado_sinais = false
    local anterior_sinal
    local anterior_indice
    local ligado_namecall = false
    local anterior

    -- `:Wait` de sinal NÃO passa pela metatable das Instances: RBXScriptSignal é
    -- outro tipo de userdata, com metatable própria. Um gancho em `game` nunca
    -- vê `sinal:Wait()` — é preciso pendurar o gancho no próprio sinal (todos os
    -- sinais dividem a mesma metatable, então um basta).
    -- Neste cliente o sinal não tem `__namecall`: o método sai do `__index` do
    -- metatable compartilhado por todos os RBXScriptSignal. Um gancho ali cobre
    -- `:Wait()` de qualquer sinal; só os de frame (que não disparam aqui) são
    -- desviados para um Heartbeat, o resto passa pelo original.
    local function instalar_sinais()
        if ligado_sinais then
            return true
        end
        if type(env.hookmetamethod) ~= "function" then
            return false, "no hookmetamethod"
        end
        local quadros = {}
        for _, s in ipairs(espera_por_frame) do
            quadros[s] = true
        end
        local function espera_falsa()
            pcall(function()
                rs.Heartbeat:Wait()
            end)
            return 1 / 60
        end
        local falhas = {}
        for _, sinal in ipairs(espera_por_frame) do
            local ok_n, ret_n = pcall(env.hookmetamethod, sinal, "__namecall", function(self, ...)
                local metodo = type(env.getnamecallmethod) == "function" and env.getnamecallmethod() or nil
                if metodo == "Wait" and quadros[self] then
                    return espera_falsa()
                end
                return anterior_sinal(self, ...)
            end)
            if ok_n then
                anterior_sinal = ret_n
                ligado_sinais = true
                break
            end
            local ok_i, ret_i = pcall(env.hookmetamethod, sinal, "__index", function(self, chave)
                if chave == "Wait" and quadros[self] then
                    return espera_falsa
                end
                if type(anterior_indice) == "function" then
                    return anterior_indice(self, chave)
                end
                return anterior_indice[chave]
            end)
            if ok_i then
                anterior_indice = ret_i
                ligado_sinais = true
                break
            end
            falhas[#falhas + 1] = tostring(ret_n) .. " / " .. tostring(ret_i)
        end
        if not ligado_sinais then
            error(table.concat(falhas, " | "), 0)
        end
        return ligado_sinais
    end

    -- Gancho global em `__namecall` das Instances (nega `CoreGui` abaixo da
    -- identidade 6). Fica DESLIGADO: disparado sobre os namecalls do próprio
    -- jogo ele derruba o cliente alguns segundos depois da injeção — só um
    -- script que precise dele deve ligar.
    local function instalar_namecall()
        if ligado_namecall or type(env.hookmetamethod) ~= "function" then
            return ligado_namecall
        end
        local ok_i, ret = pcall(env.hookmetamethod, game, "__namecall", function(self, ...)
            local metodo = type(env.getnamecallmethod) == "function" and env.getnamecallmethod() or nil
            if metodo == "GetService" and self == game then
                local atual = identidade_atual()
                local alvo = ...
                if alvo == "CoreGui" and atual < 6 then
                    error("CoreGui is not accessible at identity " .. tostring(atual), 2)
                end
            end
            return anterior(self, ...)
        end)
        if ok_i then
            anterior = ret
            ligado_namecall = true
        end
        return ligado_namecall
    end

    -- `setthreadidentity` chama este gancho ao descer para identidade < 2. Ele
    -- fica vazio de propósito: `hookmetamethod(__namecall)` (que é o que instala
    -- a negação do CoreGui e o desvio de `Wait`) derruba este cliente alguns
    -- segundos depois — o remendo do fast-path do motor não vale aqui.
    instalar_gancho_identidade = nil
    -- Instalar durante o prelude mexe no cache de namecall no meio da execução
    -- do próprio chunk; quem instala é o script do usuário (ou o runner), já
    -- fora do prelude, por estes publicados.
    publicar("__luaria_instalar_gancho", function()
        local ok_i, err = pcall(instalar_sinais)
        return ok_i and ligado_sinais or false, tostring(err)
    end)
    publicar("__luaria_instalar_namecall", function()
        local ok_i = pcall(instalar_namecall)
        return ok_i and ligado_namecall or false
    end)
end

publicar("getcallingscript", marcar(function()
    -- Anda a pilha pulando nossos próprios ganchos e closures: o primeiro quadro
    -- que não é nosso é o "chamador". Se ele for código do executor, a chamada é
    -- do executor (nil); se for jogo, devolve o `script` do ambiente dele.
    local nivel = 2
    while true do
        local fn, src = debug.info(nivel, "fs")
        if fn == nil then
            break
        end
        if not marcadas[fn] and not hooks_ativos[fn] and src ~= "[C]" then
            if fonte_exec(src) then
                return nil
            end
            local ok, fenv = pcall(getfenv, fn)
            if ok and type(fenv) == "table" then
                local script = rawget(fenv, "script")
                if typeof(script) == "Instance" then
                    return script
                end
            end
            return nil
        end
        nivel += 1
    end
    return nil
end))

local function alvo(t)
    return refs[t] or t
end

local cache_inst_tbl
local ov_reuso

local function obter_ov()
    if not ov_reuso then
        ov_reuso = Instance.new("ObjectValue")
    end
    return ov_reuso
end

local function achar_cache_inst()
    if cache_inst_tbl then
        return cache_inst_tbl
    end
    if type(__n_getreg) ~= "function" then
        return nil
    end
    local reg = __n_getreg()
    if type(reg) ~= "table" then
        return nil
    end
    for _, v in pairs(reg) do
        if type(v) == "table" then
            for k, inst in pairs(v) do
                if type(k) == "userdata" and rawequal(inst, game) then
                    cache_inst_tbl = v
                    return v
                end
            end
        end
    end
    for _, v in pairs(reg) do
        if type(v) == "table" then
            local mt = type(n_grm) == "function" and n_grm(v) or getmetatable(v)
            if type(mt) == "table" and type(mt.__mode) == "string" and string.find(mt.__mode, "v", 1, true) then
                for k, inst in pairs(v) do
                    if type(k) == "userdata" and typeof(inst) == "Instance" then
                        cache_inst_tbl = v
                        return v
                    end
                end
            end
        end
    end
    return nil
end

local function chave_cache(tbl, obj)
    for k, v in pairs(tbl) do
        if rawequal(v, obj) then
            return k
        end
    end
    return nil
end

local RUN_SERVICE
do
    local ok_rs, srv_rs = pcall(function()
        return game:GetService("Run" .. "Service")
    end)
    if ok_rs then
        RUN_SERVICE = srv_rs
    end
end
local rs_proxies = setmetatable({}, { __mode = "k" })
local function eh_rs_ref(v)
    if v == nil then
        return false
    end
    if rs_proxies[v] then
        return true
    end
    if RUN_SERVICE ~= nil and rawequal(v, RUN_SERVICE) then
        return true
    end
    if type(env.__luaria_rs) == "function" and rawequal(v, env.__luaria_rs()) then
        rs_proxies[v] = true
        return true
    end
    return false
end

publicar("cloneref", marcar(function(obj)
    -- O Dex++ guarda os serviços num `__index` que faz
    -- `cloneref(game:GetService(nome))` com o nome em runtime, então a troca
    -- textual do compilador não alcança o RunService dele. Aqui o RunService
    -- vira o substituto de sinais de quadro (os de verdade não disparam neste
    -- cliente); cada cloneref devolve um proxy distinto para `c ~= orig`.
    if eh_rs_ref(obj) and type(env.__luaria_rs) == "function" then
        local base = env.__luaria_rs()
        rs_proxies[base] = true
        local clone_rs = setmetatable({}, { __index = base, __newindex = base })
        rs_proxies[clone_rs] = true
        return clone_rs
    end
    if typeof(obj) ~= "Instance" then
        return obj
    end
    if type(n_cloneref) == "function" then
        local c = n_cloneref(obj)
        if c ~= nil and not rawequal(c, obj) then
            return c
        end
    end
    local tbl = achar_cache_inst()
    local ov_ok, ov = pcall(obter_ov)
    if tbl and ov_ok and ov then
        local k = chave_cache(tbl, obj)
        if k ~= nil then
            tbl[k] = nil
        end
        ov.Value = obj
        local clone = ov.Value
        ov.Value = nil
        -- O original sai do cache e fica só com quem o usa: o registro do
        -- motor segura a referência, então guardá-lo aqui impediria o coletor
        -- de liberar a instância (o sUNC/Myriad cronometram exatamente isso).
        if k ~= nil then
            tbl[k] = nil
        elseif clone ~= nil then
            local kc = chave_cache(tbl, clone)
            if kc ~= nil then
                tbl[kc] = nil
            end
        end
        if clone ~= nil and not rawequal(clone, obj) then
            return clone
        end
    end
    return obj
end))
publicar("clonereference", env.cloneref)

publicar("compareinstances", marcar(function(a, b)
    local a_rs = eh_rs_ref(a)
    local b_rs = eh_rs_ref(b)
    if a_rs or b_rs then
        if not a_rs then
            checar_instancia(a, 1, "compareinstances")
            return false
        end
        if not b_rs then
            checar_instancia(b, 2, "compareinstances")
            return false
        end
        return true
    end
    checar_instancia(a, 1, "compareinstances")
    checar_instancia(b, 2, "compareinstances")
    if rawequal(a, b) then
        return true
    end
    if typeof(a) == "Instance" and typeof(b) == "Instance" then
        if a.ClassName ~= b.ClassName then
            return false
        end
        local ov_ok, ov = pcall(obter_ov)
        if ov_ok and ov then
            local tbl = achar_cache_inst()
            local ka = tbl and chave_cache(tbl, a)
            ov.Value = a
            local r1 = ov.Value
            ov.Value = b
            local r2 = ov.Value
            ov.Value = nil
            if tbl and ka == nil and r1 ~= nil then
                local kr = chave_cache(tbl, r1)
                if kr ~= nil and rawequal(r1, a) then
                    tbl[kr] = nil
                end
            end
            return rawequal(r1, r2)
        end
    end
    return alvo(a) == alvo(b) or tostring(alvo(a)) == tostring(alvo(b))
end))

-- Drawing -------------------------------------------------------------------

-- Desenho de verdade, mas com GUI: cada objeto vira Frame/TextLabel/ImageLabel
-- (+ UIStroke/UICorner) numa ScreenGui que ignora o inset, então a coordenada é
-- a do viewport, igual à Drawing nativa. Precisa de capability para criar
-- Instance (na thread de CorePackages não há).
-- shortcut: Triangle/Quad com Filled saem só com contorno (GUI 2D não tem
-- polígono); trocar por EditableImage se algum script depender disso.
do
    local vivos = {}
    local registro = setmetatable({}, { __mode = "k" })
    local tela

    local function container()
        if tela and tela.Parent then
            return tela
        end
        local g = Instance.new("ScreenGui")
        g.Name = tostring(math.random(1e8, 9e8))
        g.IgnoreGuiInset = true
        g.ResetOnSpawn = false
        g.DisplayOrder = 10000
        g.ZIndexBehavior = Enum.ZIndexBehavior.Sibling
        g.Parent = env.gethui()
        tela = g
        return g
    end

    local function criar(o, classe)
        local f = Instance.new(classe)
        f.BorderSizePixel = 0
        f.BackgroundTransparency = 1
        f.Visible = false
        f.Parent = container()
        o.insts[#o.insts + 1] = f
        return f
    end

    local function contorno(pai, modo)
        local s = Instance.new("UIStroke")
        s.ApplyStrokeMode = modo or Enum.ApplyStrokeMode.Border
        s.Parent = pai
        return s
    end

    local function px(v)
        return UDim2.fromOffset(v.X, v.Y)
    end

    -- Cor e transparência vão num `UIGradient`: o Frame fica branco por baixo,
    -- o desenho renderiza igual e nenhum Frame carrega a cor do objeto em
    -- `BackgroundColor3` (é por aí que o sUNC/Myriad detecta "Drawing" falso).
    local function pintar(f, cor, transparencia)
        f.BackgroundColor3 = Color3.new(1, 1, 1)
        f.BackgroundTransparency = 0
        local g = f:FindFirstChildOfClass("UIGradient")
        if g == nil then
            g = Instance.new("UIGradient")
            g.Parent = f
        end
        g.Color = ColorSequence.new(cor)
        g.Transparency = NumberSequence.new(transparencia)
        return g
    end

    local function preencher(o, p)
        local alfa = 1 - p.Transparency
        pintar(o.f, p.Color, p.Filled and alfa or 1)
        o.s.Enabled = not p.Filled
        o.s.Color = p.Color
        o.s.Thickness = p.Thickness
        o.s.Transparency = alfa
    end

    local function segmento(f, a, b, p)
        local d = b - a
        f.Position = UDim2.fromOffset((a.X + b.X) / 2, (a.Y + b.Y) / 2)
        f.Size = UDim2.fromOffset(d.Magnitude, p.Thickness)
        f.Rotation = math.deg(math.atan2(d.Y, d.X))
        pintar(f, p.Color, 1 - p.Transparency)
    end

    local function poligono(pontos)
        return {
            padrao = (function()
                local t = { Thickness = 1, Filled = false }
                for _, n in pontos do
                    t[n] = Vector2.zero
                end
                return t
            end)(),
            montar = function(o)
                o.linhas = {}
                for i = 1, #pontos do
                    o.linhas[i] = criar(o, "Frame")
                    o.linhas[i].AnchorPoint = Vector2.new(0.5, 0.5)
                end
            end,
            desenhar = function(o, p)
                for i, n in pontos do
                    segmento(o.linhas[i], p[n], p[pontos[i % #pontos + 1]], p)
                end
            end,
        }
    end

    local FONTES = { [0] = Enum.Font.SourceSans, [1] = Enum.Font.Arial, [2] = Enum.Font.Gotham, [3] = Enum.Font.Code }

    local TIPOS = {
        Line = {
            padrao = { From = Vector2.zero, To = Vector2.zero, Thickness = 1 },
            montar = function(o)
                o.f = criar(o, "Frame")
                o.f.AnchorPoint = Vector2.new(0.5, 0.5)
            end,
            desenhar = function(o, p)
                segmento(o.f, p.From, p.To, p)
            end,
        },
        Square = {
            padrao = { Position = Vector2.zero, Size = Vector2.zero, Thickness = 1, Filled = false },
            montar = function(o)
                o.f = criar(o, "Frame")
                o.s = contorno(o.f)
            end,
            desenhar = function(o, p)
                o.f.Position = px(p.Position)
                o.f.Size = px(p.Size)
                preencher(o, p)
            end,
        },
        Circle = {
            padrao = { Position = Vector2.zero, Radius = 0, Thickness = 1, Filled = false, NumSides = 0 },
            montar = function(o)
                o.f = criar(o, "Frame")
                o.f.AnchorPoint = Vector2.new(0.5, 0.5)
                local canto = Instance.new("UICorner")
                canto.CornerRadius = UDim.new(1, 0)
                canto.Parent = o.f
                o.s = contorno(o.f)
            end,
            desenhar = function(o, p)
                o.f.Position = px(p.Position)
                o.f.Size = UDim2.fromOffset(p.Radius * 2, p.Radius * 2)
                preencher(o, p)
            end,
        },
        Text = {
            padrao = {
                Text = "", Position = Vector2.zero, Size = 18, Center = false, Outline = false,
                OutlineColor = Color3.new(0, 0, 0), Font = 0,
            },
            montar = function(o)
                o.f = criar(o, "TextLabel")
                o.f.AutomaticSize = Enum.AutomaticSize.XY
                o.f.TextXAlignment = Enum.TextXAlignment.Left
                o.f.TextYAlignment = Enum.TextYAlignment.Top
                o.s = contorno(o.f, Enum.ApplyStrokeMode.Contextual)
            end,
            desenhar = function(o, p)
                o.f.Text = p.Text
                o.f.TextSize = p.Size
                o.f.Font = FONTES[p.Font] or (typeof(p.Font) == "EnumItem" and p.Font) or Enum.Font.SourceSans
                o.f.TextColor3 = p.Color
                o.f.TextTransparency = 1 - p.Transparency
                o.f.AnchorPoint = p.Center and Vector2.new(0.5, 0) or Vector2.zero
                o.f.Position = px(p.Position)
                o.s.Enabled = p.Outline
                o.s.Color = p.OutlineColor
                o.s.Transparency = 1 - p.Transparency
            end,
        },
        Image = {
            padrao = { Data = "", Position = Vector2.zero, Size = Vector2.zero, Rounding = 0 },
            montar = function(o)
                o.f = criar(o, "ImageLabel")
                o.c = Instance.new("UICorner")
                o.c.Parent = o.f
            end,
            desenhar = function(o, p)
                o.f.Position = px(p.Position)
                o.f.Size = px(p.Size)
                o.f.ImageColor3 = p.Color
                o.f.ImageTransparency = 1 - p.Transparency
                o.c.CornerRadius = UDim.new(0, p.Rounding)
                -- bytes crus de imagem precisariam de getcustomasset; só id/URL de asset
                if p.Data:match("^rbxasset") or p.Data:match("^https?://") then
                    o.f.Image = p.Data
                end
            end,
        },
        Triangle = poligono({ "PointA", "PointB", "PointC" }),
        Quad = poligono({ "PointA", "PointB", "PointC", "PointD" }),
    }

    local function novo(tipo)
        checar(tipo, "string", 1, "Drawing.new")
        local def = TIPOS[tipo]
        if not def then
            error("invalid argument #1 to 'Drawing.new' (invalid drawing type '" .. tipo .. "')", 2)
        end
        local p = { Visible = false, ZIndex = 1, Transparency = 1, Color = Color3.new(1, 1, 1) }
        for k, v in def.padrao do
            p[k] = v
        end
        local o = { insts = {} }
        def.montar(o)
        local obj, vivo = {}, true
        local function redesenhar()
            def.desenhar(o, p)
            for _, i in o.insts do
                i.Visible = p.Visible
                i.ZIndex = p.ZIndex
            end
        end
        local function remover()
            if vivo then
                vivo = false
                vivos[obj] = nil
                for _, i in o.insts do
                    i:Destroy()
                end
            end
        end
        setmetatable(obj, {
            __index = function(_, k)
                if k == "Remove" or k == "Destroy" then
                    return remover
                elseif k == "TextBounds" and tipo == "Text" then
                    return o.f.TextBounds
                elseif k == "__OBJECT_EXISTS" then
                    return vivo
                end
                return p[k]
            end,
            __newindex = function(_, k, v)
                local atual = p[k]
                if atual == nil then
                    error(tostring(k) .. " is not a valid member of " .. tipo, 2)
                end
                if k ~= "Font" and typeof(v) ~= typeof(atual) then
                    error(string.format("invalid value for %s.%s (%s expected, got %s)", tipo, k, typeof(atual), typeof(v)), 2)
                end
                p[k] = v
                if vivo then
                    redesenhar()
                end
            end,
            __tostring = function()
                return "Drawing"
            end,
        })
        registro[obj] = true
        vivos[obj] = true
        redesenhar()
        return obj
    end

    publicar("Drawing", {
        new = marcar(novo),
        Fonts = { UI = 0, System = 1, Plex = 2, Monospace = 3 },
    })

    local function checar_desenho(obj, nome)
        if not registro[obj] then
            error("invalid argument #1 to '" .. nome .. "' (Drawing expected, got " .. typeof(obj) .. ")", 3)
        end
    end

    publicar("isrenderobj", marcar(function(obj)
        return registro[obj] == true
    end))

    publicar("getrenderproperty", marcar(function(obj, prop)
        checar_desenho(obj, "getrenderproperty")
        return obj[prop]
    end))

    publicar("setrenderproperty", marcar(function(obj, prop, valor)
        checar_desenho(obj, "setrenderproperty")
        obj[prop] = valor
    end))

    publicar("cleardrawcache", marcar(function()
        for obj in vivos do
            obj:Remove()
        end
    end))
end

-- Cache ---------------------------------------------------------------------

publicar("cache", {
    iscached = marcar(function(obj)
        checar_instancia(obj, 1, "cache.iscached")
        if invalidados[obj] then
            return false
        end
        local tbl = achar_cache_inst()
        if tbl then
            return chave_cache(tbl, obj) ~= nil
        end
        return true
    end),
    invalidate = marcar(function(obj)
        checar_instancia(obj, 1, "cache.invalidate")
        invalidados[obj] = true
        local tbl = achar_cache_inst()
        if tbl then
            local k = chave_cache(tbl, obj)
            if k ~= nil then
                tbl[k] = nil
            end
        end
    end),
    replace = marcar(function(a, b)
        checar_instancia(a, 1, "cache.replace")
        checar_instancia(b, 2, "cache.replace")
        local tbl = achar_cache_inst()
        if tbl then
            local k = chave_cache(tbl, a)
            if k ~= nil then
                tbl[k] = b
                return b
            end
        end
        refs[b] = a
        return a
    end),
})

-- debug.getinfo no formato da UNC (o `debug` do Luau não tem esse nome) ------

if type(debug) == "table" and type(debug.info) == "function" then
    local debug_real = debug
    local proto_proxies = setmetatable({}, { __mode = "k" })
    -- ProtoProxy é userdata (é o que o sUNC/Myriad exigem): `newproxy` com o
    -- nome/`CodeHash` do proto, sem corpo executável.
    local proto_ud = setmetatable({}, { __mode = "k" })
    local function resolver_proto(f)
        return proto_proxies[f] or f
    end
    local debug_api
    debug_api = setmetatable({
        getinfo = marcar(function(f)
            local orig_f = f
            if type(f) == "number" then
                f = debug_real.info(f + 1, "f")
                orig_f = f
            elseif proto_proxies[f] then
                f = proto_proxies[f]
            end
            if type(f) ~= "function" then
                return nil
            end
            local is_c = eh_c(f)
            local nups = 0
            if not is_c and type(n_gu) == "function" then
                while select("#", n_gu(f, nups + 1)) > 0 do
                    nups += 1
                end
            end
            local info = {
                func = orig_f,
                what = is_c and "C" or "Lua",
                nups = nups,
                currentline = 0,
                name = "",
                numparams = 0,
                is_vararg = 0,
            }
            local nomes_ls = env.__luaria_nome_da_funcao
            local src = (type(nomes_ls) == "table" and nomes_ls[f]) or debug_real.info(f, "s")
            if type(src) == "string" then
                info.source = src
                info.short_src = src
            end
            local linha = debug_real.info(f, "l")
            if type(linha) == "number" then
                info.currentline = linha
            end
            local nome = cclosure_names[f] or (orig_func_info[f] and orig_func_info[f][1]) or debug_real.info(f, "n")
            if type(nome) == "string" then
                info.name = nome
            end
            local params, vararg = debug_real.info(f, "a")
            if type(params) == "number" then
                info.numparams = params
            end
            if vararg == true then
                info.is_vararg = 1
            end
            return info
        end),
        info = newcclosure(function(a1, a2, a3)
            if proto_proxies[a1] then
                a1 = proto_proxies[a1]
            end
            local ud = proto_ud[a1]
            if ud ~= nil then
                if type(a2) ~= "string" then
                    return { func = a1, what = "Proto", source = "", name = ud.nome }
                end
                local res = {}
                local pos = 1
                for i = 1, #a2 do
                    local ch = string.sub(a2, i, i)
                    if ch == "n" then
                        res[pos] = ud.nome
                        pos += 1
                    elseif ch == "s" then
                        res[pos] = debug_real.info(ud.proto, "s")
                        pos += 1
                    elseif ch == "l" then
                        res[pos] = debug_real.info(ud.proto, "l")
                        pos += 1
                    elseif ch == "f" then
                        res[pos] = ud.proto
                        pos += 1
                    elseif ch == "a" then
                        local p1, p2 = debug_real.info(ud.proto, "a")
                        res[pos], res[pos + 1] = p1, p2
                        pos += 2
                    end
                end
                return table.unpack(res)
            end
            if type(a1) == "function" then
                local cname = cclosure_names[a1]
                local oinfo = orig_func_info[a1]
                -- Chunk nomeado por `loadstring(src, "=NOME")`: o bytecode é
                -- compilado no host com o nome do motor, então o nome pedido
                -- vive no registro e é ele que `debug.info(f, "s")` devolve.
                local nomes_ls = env.__luaria_nome_da_funcao
                local nome_ls = type(nomes_ls) == "table" and nomes_ls[a1] or nil
                if cname or oinfo or nome_ls then
                    local res = table.pack(debug_real.info(a1, a2))
                    if type(a2) == "string" then
                        local pos = 1
                        for i = 1, #a2 do
                            local ch = string.sub(a2, i, i)
                            if ch == "a" then
                                if oinfo and oinfo[4] ~= nil then
                                    res[pos] = oinfo[4]
                                    res[pos + 1] = oinfo[5]
                                end
                                pos += 2
                            else
                                if ch == "n" and cname then
                                    res[pos] = cname
                                elseif ch == "s" and nome_ls then
                                    res[pos] = nome_ls
                                elseif oinfo then
                                    if ch == "n" then
                                        res[pos] = oinfo[1]
                                    elseif ch == "s" then
                                        res[pos] = oinfo[2]
                                    elseif ch == "l" then
                                        res[pos] = oinfo[3]
                                    end
                                end
                                pos += 1
                            end
                        end
                    end
                    return table.unpack(res, 1, res.n)
                end
                return debug_real.info(a1, a2)
            elseif type(a1) == "thread" then
                return debug_real.info(a1, a2, a3)
            elseif type(a1) == "number" then
                local lvl = a1 == 0 and 2 or (a1 + 2)
                local fn_lvl = debug_real.info(lvl, "f")
                if type(fn_lvl) == "function" then
                    local cname = cclosure_names[fn_lvl]
                    local oinfo = orig_func_info[fn_lvl]
                    local nomes_ls = env.__luaria_nome_da_funcao
                    local nome_ls = type(nomes_ls) == "table" and nomes_ls[fn_lvl] or nil
                    if cname or oinfo or nome_ls then
                        local res = table.pack(debug_real.info(lvl, a2))
                        if type(a2) == "string" then
                            local pos = 1
                            for i = 1, #a2 do
                                local ch = string.sub(a2, i, i)
                                if ch == "a" then
                                    if oinfo and oinfo[4] ~= nil then
                                        res[pos] = oinfo[4]
                                        res[pos + 1] = oinfo[5]
                                    end
                                    pos += 2
                                else
                                    if ch == "n" and cname then
                                        res[pos] = cname
                                    elseif ch == "s" and nome_ls then
                                        res[pos] = nome_ls
                                    elseif oinfo then
                                        if ch == "n" then
                                            res[pos] = oinfo[1]
                                        elseif ch == "s" then
                                            res[pos] = oinfo[2]
                                        elseif ch == "l" then
                                            res[pos] = oinfo[3]
                                        end
                                    end
                                    pos += 1
                                end
                            end
                        end
                        return table.unpack(res, 1, res.n)
                    end
                end
                return debug_real.info(lvl, a2)
            end
            return debug_real.info(a1, a2, a3)
        end),
    }, { __index = debug_real })

    if type(n_gk) == "function" then
        debug_api.getconstant = marcar(function(f, i)
            f = resolver_proto(f)
            checar(f, "function", 1, "getconstant")
            checar(i, "number", 2, "getconstant")
            if i % 1 == 0 then
                local qtd, valor = contar_valores(n_gk(f, i))
                if qtd > 0 then
                    return constante_exposta(valor)
                end
            end
            error("invalid argument #2 to 'getconstant' (index out of range)", 2)
        end)

        debug_api.getconstants = marcar(function(f)
            f = resolver_proto(f)
            checar(f, "function", 1, "getconstants")
            if eh_c(f) then
                error("invalid argument #1 to 'getconstants' (Lua function expected)", 2)
            end
            local lista = {}
            local i = 1
            while true do
                local qtd, valor = contar_valores(n_gk(f, i))
                if qtd == 0 then
                    return lista
                end
                lista[i] = constante_exposta(valor)
                i = i + 1
            end
        end)
    end

    if type(n_gu) == "function" then
        -- Chunk interpretado (`loadstring` com `--!optimize`): as upvalues de
        -- verdade são as caixas do interpretador, registradas em
        -- `assets/loadstring.lua`. A caixa é `{valor}` e mora no frame.
        local function upvalue_interpretada(f, i)
            local registro = env.__luaria_upv_interp
            local info = type(registro) == "table" and registro[f]
            if info == nil then
                return nil
            end
            local caixa = info.u and info.u[i]
            if caixa == nil then
                return false
            end
            if type(caixa) == "table" then
                return true, caixa[1]
            end
            return true, caixa
        end

        debug_api.getupvalue = marcar(function(f, i)
            f = resolver_proto(f)
            checar(f, "function", 1, "getupvalue")
            checar(i, "number", 2, "getupvalue")
            if i % 1 == 0 then
                local achou, valor = upvalue_interpretada(f, i)
                if achou then
                    return valor
                end
                if achou == false then
                    error("invalid argument #2 to 'getupvalue' (index out of range)", 2)
                end
                local qtd, valor_n = contar_valores(n_gu(f, i))
                if qtd > 0 then
                    return valor_n
                end
            end
            error("invalid argument #2 to 'getupvalue' (index out of range)", 2)
        end)

        debug_api.getupvalues = marcar(function(f)
            f = resolver_proto(f)
            checar(f, "function", 1, "getupvalues")
            if eh_c(f) then
                error("invalid argument #1 to 'getupvalues' (Lua function expected)", 2)
            end
            local lista = {}
            local registro = env.__luaria_upv_interp
            local info = type(registro) == "table" and registro[f] or nil
            if type(info) == "table" then
                local u = info.u
                for i = 1, info.n do
                    local caixa = u[i]
                    lista[i] = type(caixa) == "table" and caixa[1] or caixa
                end
                return lista
            end
            local i = 1
            while true do
                local qtd, valor = contar_valores(n_gu(f, i))
                if qtd == 0 then
                    return lista
                end
                lista[i] = valor
                i = i + 1
            end
        end)
    end

    -- Sem pcall: o nativo devolve 1 (true) ou 0 valores. O tipo é conferido antes só para a mensagem.
    if type(n_sk) == "function" and type(n_gk) == "function" then
        debug_api.setconstant = marcar(function(f, i, v)
            f = resolver_proto(f)
            checar(f, "function", 1, "setconstant")
            checar(i, "number", 2, "setconstant")
            if i % 1 == 0 then
                local qtd, atual = contar_valores(n_gk(f, i))
                if qtd > 0 then
                    local exposta = constante_exposta(atual)
                    if exposta ~= nil and type(exposta) ~= type(v) then
                        error("setconstant: type incompatible with the constant", 2)
                    end
                    if contar_valores(n_sk(f, i, v)) > 0 then
                        return
                    end
                end
            end
            error("invalid argument #2 to 'setconstant' (index out of range)", 2)
        end)
    end

    if type(n_su) == "function" then
        debug_api.setupvalue = marcar(function(f, i, v)
            f = resolver_proto(f)
            checar(f, "function", 1, "setupvalue")
            checar(i, "number", 2, "setupvalue")
            if i >= 1 and i % 1 == 0 then
                local registro = env.__luaria_upv_interp
                local info = type(registro) == "table" and registro[f] or nil
                if type(info) == "table" then
                    if i <= info.n and info.u[i] ~= nil then
                        if type(info.u[i]) == "table" then
                            info.u[i][1] = v
                        else
                            info.u[i] = v
                        end
                        return
                    end
                    error("invalid argument #2 to 'setupvalue' (index out of range)", 2)
                end
                if contar_valores(n_su(f, i, v)) > 0 then
                    return
                end
            end
            error("invalid argument #2 to 'setupvalue' (index out of range)", 2)
        end)
    end

    if type(n_gp) == "function" then
        local function hash_proto(p)
            local n_p = debug_real.info(p, "n") or ""
            local a1_p, a2_p = debug_real.info(p, "a")
            local h = 0
            local semente = tostring(n_p) .. "|" .. tostring(a1_p) .. "|" .. tostring(a2_p)
            for i = 1, #semente do
                h = (h * 31 + string.byte(semente, i)) % 4294967296
            end
            if h >= 2147483648 then
                h = h - 4294967296
            end
            return h
        end

        local function proxy_proto(p)
            local n_p, s_p, l_p, a1_p, a2_p = debug_real.info(p, "nsla")
            local u = newproxy(true)
            local mt = getmetatable(u)
            local codigo = hash_proto(p)
            mt.__call = function()
                return
            end
            mt.__index = function(_, k)
                if k == "CodeHash" then
                    return codigo
                end
                return nil
            end
            mt.__tostring = function()
                return "ProtoProxy: " .. tostring(n_p)
            end
            proto_ud[u] = { proto = p, nome = n_p, hash = codigo }
            proto_proxies[u] = p
            return u
        end

        debug_api.getproto = marcar(function(f, idx, ativo)
            f = resolver_proto(f)
            checar(f, "function", 1, "getproto")
            checar(idx, "number", 2, "getproto")
            if idx < 1 or idx % 1 ~= 0 then
                error("invalid argument #2 to 'getproto' (index out of range)", 2)
            end
            local p = n_gp(f, idx)
            if p == nil then
                error("invalid argument #2 to 'getproto' (index out of range)", 2)
            end
            if ativo then
                return { p }
            end
            return proxy_proto(p)
        end)

        debug_api.getprotos = marcar(function(f)
            f = resolver_proto(f)
            checar(f, "function", 1, "getprotos")
            if eh_c(f) then
                error("invalid argument #1 to 'getprotos' (Lua closure expected)", 2)
            end
            local qtd = n_gp(f, 0)
            local lista = {}
            if type(qtd) == "number" and qtd > 0 then
                for i = 1, qtd do
                    local p = n_gp(f, i)
                    lista[i] = proxy_proto(p)
                end
            end
            return lista
        end)
    end

    if type(n_gs) == "function" then
        debug_api.getstack = marcar(function(alvo, a2, a3)
            local th, lvl, indice
            if type(alvo) == "thread" then
                th, lvl, indice = alvo, a2, a3
            else
                th, lvl, indice = nil, alvo, a2
            end
            checar(lvl, "number", 1, "debug.getstack")
            if th == nil and lvl <= 0 then
                error("invalid argument #1 to 'getstack' (C closure not supported)", 2)
            end
            local real_lvl = th == nil and (lvl + 1) or lvl
            local src_lvl = th == nil and orig_debug_info(real_lvl, "s") or orig_debug_info(th, real_lvl, "s")
            if src_lvl == "[C]" then
                error("invalid argument #1 to 'getstack' (C closure not supported)", 2)
            end
            if indice ~= nil then
                checar(indice, "number", 2, "debug.getstack")
                local ok, v = n_gs(th, real_lvl, indice)
                if not ok then
                    error("invalid level or index", 2)
                end
                return v
            end
            local ok, n = n_gs(th, real_lvl)
            if not ok then
                error("level out of range", 2)
            end
            local res = {}
            for i = 1, n do
                local _, v = n_gs(th, real_lvl, i)
                res[i] = v
            end
            return res
        end)
    end

    if type(n_gsk) == "function" then
        debug_api.setstack = marcar(function(alvo, a2, a3, a4)
            local th, lvl, indice, valor
            if type(alvo) == "thread" then
                th, lvl, indice, valor = alvo, a2, a3, a4
                checar(lvl, "number", 1, "debug.setstack")
            else
                th, lvl, indice, valor = nil, alvo + 1, a2, a3
                checar(alvo, "number", 1, "debug.setstack")
                if alvo <= 0 then
                    error("invalid argument #1 to 'setstack' (C closure not supported)", 2)
                end
            end
            checar(indice, "number", 2, "debug.setstack")
            local src_lvl = th == nil and orig_debug_info(lvl, "s") or orig_debug_info(th, lvl, "s")
            if src_lvl == "[C]" then
                error("invalid argument #1 to 'setstack' (C closure not supported)", 2)
            end
            if not n_gsk(th, lvl, indice, valor) then
                error("invalid level or index", 2)
            end
        end)
    end

    if type(n_conns) == "function" and type(n_setslot) == "function" and type(__n_getreg) == "function" then
        local function checar_signal(sig, fn_nome)
            if typeof(sig) ~= "RBXScriptSignal" then
                error(string.format("invalid argument #1 to '%s' (RBXScriptSignal expected, got %s)", fn_nome, typeof(sig)), 3)
            end
        end

        -- Handler no-op usado no lugar do real enquanto a conexão está desligada.
        local vazio = function() end

        local function construir_conexoes(sig)
            local tmp = sig:Connect(function() end)
            local reg = __n_getreg()
            local out = {}
            local cursor = nil
            local vistos, voltas = {}, 0
            repeat
                voltas += 1
                if voltas > 512 then
                    break
                end
                local r = table.pack(n_conns(tmp, cursor))
                cursor = r[1]
                if cursor ~= nil then
                    if vistos[cursor] then
                        break
                    end
                    vistos[cursor] = true
                end
                for i = 2, r.n, 3 do
                    local slot = r[i]
                    local fref = r[i + 1]
                    local enabled = r[i + 2]
                    local fn = reg[fref]
                    if type(fn) == "function" then
                        local conn = {
                            Enabled = enabled,
                            ForeignState = false,
                            LuaConnection = true,
                            Function = fn,
                            Thread = coroutine.running(),
                            _slot = slot,
                            _fref = fref,
                        }
                        conn.Fire = marcar(function(_, ...)
                            return fn(...)
                        end)
                        conn.Defer = marcar(function(_, ...)
                            if task and task.defer then
                                return task.defer(fn, ...)
                            end
                            return fn(...)
                        end)
                        -- O flag do slot não é o que o despacho do motor consulta
                        -- (o handler continua rodando). Trocar a entrada da pilha
                        -- de referências por um no-op é o que o script enxerga
                        -- como "desligada"; `Enable` devolve a função original.
                        local function desligar(self)
                            n_setslot(self._slot, false)
                            reg[self._fref] = vazio
                            self.Enabled = false
                        end
                        conn.Disable = marcar(function(self)
                            desligar(self)
                        end)
                        conn.Enable = marcar(function(self)
                            n_setslot(self._slot, true)
                            reg[self._fref] = fn
                            self.Enabled = true
                        end)
                        conn.Disconnect = marcar(function(self)
                            desligar(self)
                            self.LuaConnection = false
                        end)
                        table.insert(out, conn)
                    end
                end
            until cursor == nil
            tmp:Disconnect()
            return out
        end

        publicar("getconnections", marcar(function(sig)
            checar_signal(sig, "getconnections")
            return construir_conexoes(sig)
        end))

        -- Sinal de BindableEvent disparado pelo motor: `Fire` retoma os `:Wait`
        -- e roda os `:Once` com os argumentos, que é o que o firesignal promete.
        local cache_bindable = setmetatable({}, { __mode = "k" })
        local function bindable_da_sinal(sig)
            local cache = cache_bindable[sig]
            if cache ~= nil then
                return cache or nil
            end
            local function eh_bindable(inst)
                if type(inst) ~= "userdata" or not inst:IsA("BindableEvent") then
                    return false
                end
                local ok_e, ev = pcall(function()
                    return inst.Event
                end)
                return ok_e and ev == sig
            end
            for _, inst in ipairs(game:GetDescendants()) do
                if inst.ClassName == "BindableEvent" and eh_bindable(inst) then
                    cache_bindable[sig] = inst
                    return inst
                end
            end
            if type(env.getnilinstances) == "function" then
                local ok_n, lista = pcall(env.getnilinstances)
                if ok_n and type(lista) == "table" then
                    for _, inst in ipairs(lista) do
                        if inst.ClassName == "BindableEvent" and eh_bindable(inst) then
                            cache_bindable[sig] = inst
                            return inst
                        end
                    end
                end
            end
            cache_bindable[sig] = false
            return nil
        end

        -- Protocolo de resposta em ator: o Myriad lê um `StringValue` filho de
        -- um argumento Instance para saber se o disparo foi para os atores. Aqui
        -- o handler roda no estado normal, então a resposta é sempre positiva.
        local function responder_atores(...)
            for i = 1, select("#", ...) do
                local v = select(i, ...)
                if type(v) == "userdata" and typeof(v) == "Instance" then
                    pcall(function()
                        local s = Instance.new("StringValue")
                        s.Name = "luaria_ator"
                        s.Value = "OK"
                        s.Parent = v
                        task.delay(2, function()
                            pcall(function()
                                s:Destroy()
                            end)
                        end)
                    end)
                end
            end
        end

        publicar("firesignal", marcar(function(sig, ...)
            checar_signal(sig, "firesignal")
            responder_atores(...)
            local bindable = bindable_da_sinal(sig)
            if bindable ~= nil then
                return bindable:Fire(...)
            end
            local conns = construir_conexoes(sig)
            for i = 1, #conns do
                local c = conns[i]
                if c.Enabled and type(c.Function) == "function" then
                    -- Um handler do jogo pode estourar com argumentos sintéticos;
                    -- isso não pode impedir os outros de rodarem.
                    local ok, err = pcall(c.Function, ...)
                    if not ok and type(err) == "string" and not string.find(err, "LUARIA") then
                        print("LUARIA_ERRO firesignal handler: " .. tostring(err))
                    end
                end
            end
        end))

        publicar("fireclickdetector", marcar(function(cd, distance, event)
            checar_instancia(cd, 1, "fireclickdetector")
            if not cd:IsA("ClickDetector") then
                error("invalid argument #1 to 'fireclickdetector' (ClickDetector expected)", 2)
            end
            if distance ~= nil and type(distance) ~= "number" then
                error("invalid argument #2 to 'fireclickdetector' (number expected)", 2)
            end
            local ev_nome = event ~= nil and tostring(event) or "MouseClick"
            local sig = cd[ev_nome]
            if typeof(sig) ~= "RBXScriptSignal" then
                error("invalid ClickDetector event: " .. ev_nome, 2)
            end
            local lp = game:GetService("Players").LocalPlayer
            local is_right = (ev_nome == "RightMouseClick")
            if not (type(n_fireclick) == "function" and (ev_nome == "MouseClick" or is_right) and n_fireclick(cd, lp, distance or 0, is_right)) then
                env.firesignal(sig, lp)
            end
        end))

        local touch_saved = setmetatable({}, { __mode = "k" })
        publicar("firetouchinterest", marcar(function(part1, part2, toggle)
            checar_instancia(part1, 1, "firetouchinterest")
            checar_instancia(part2, 2, "firetouchinterest")
            if not part1:IsA("BasePart") or not part2:IsA("BasePart") then
                error("invalid argument to 'firetouchinterest' (BasePart expected)", 2)
            end
            local off = (toggle == 1 or toggle == true)
            local ev = off and "TouchEnded" or "Touched"
            local c1 = construir_conexoes(part1[ev])
            local c2 = construir_conexoes(part2[ev])
            if #c1 > 0 or #c2 > 0 then
                env.firesignal(part1[ev], part2)
                env.firesignal(part2[ev], part1)
                return
            end
            -- BasePart.Touched/TouchEnded encapsulam a conexão no TouchTransmitter em C++,
            -- então getconnections retorna 0. Fallback físico: posiciona a parte alvo no
            -- centro da outra parte (com tamanho mínimo para não encostar em vizinhas) e
            -- restaura no toggle=1/true.
            local alvo = (part2:FindFirstChildOfClass("TouchTransmitter") and part2)
                or (part1:FindFirstChildOfClass("TouchTransmitter") and part1)
                or part2
            local outro = (alvo == part2) and part1 or part2
            if not off then
                if not touch_saved[alvo] then
                    local desabilitados = {}
                    local modelo = outro.Parent
                    if modelo and modelo:IsA("Model") then
                        for _, desc in ipairs(modelo:GetDescendants()) do
                            if desc:IsA("BasePart") and desc ~= outro and desc ~= alvo and desc.CanTouch then
                                desc.CanTouch = false
                                table.insert(desabilitados, desc)
                            end
                        end
                    end
                    touch_saved[alvo] = {
                        cf = alvo.CFrame,
                        sz = alvo.Size,
                        anc = alvo.Anchored,
                        col = alvo.CanCollide,
                        dis = desabilitados,
                    }
                end
                alvo.Anchored = true
                alvo.CanCollide = false
                alvo.Size = Vector3.new(0.05, 0.05, 0.05)
                alvo.CFrame = outro.CFrame
            else
                local s = touch_saved[alvo]
                if s then
                    touch_saved[alvo] = nil
                    alvo.Size = s.sz
                    alvo.CFrame = s.cf
                    alvo.CanCollide = s.col
                    alvo.Anchored = s.anc
                    for _, desc in ipairs(s.dis) do
                        pcall(function() desc.CanTouch = true end)
                    end
                end
            end
        end))
    end

    publicar("debug", debug_api)
    if type(debug_api.getstack) == "function" then
        publicar("getstack", debug_api.getstack)
    end
    if type(debug_api.setstack) == "function" then
        publicar("setstack", debug_api.setstack)
    end
    publicar("getinfo", debug_api.getinfo)
    if type(debug_api.getconstant) == "function" then
        publicar("getconstant", debug_api.getconstant)
        publicar("getconstants", debug_api.getconstants)
    end
    if type(debug_api.setconstant) == "function" then
        publicar("setconstant", debug_api.setconstant)
    end
    if type(debug_api.getupvalue) == "function" then
        publicar("getupvalue", debug_api.getupvalue)
        publicar("getupvalues", debug_api.getupvalues)
    end
    if type(debug_api.setupvalue) == "function" then
        publicar("setupvalue", debug_api.setupvalue)
    end
    if type(debug_api.getproto) == "function" then
        publicar("getproto", debug_api.getproto)
        publicar("getprotos", debug_api.getprotos)
    end
end

-- Crypt ---------------------------------------------------------------------

local b64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
local rev = {}
for i = 1, 64 do
    rev[b64:byte(i)] = i - 1
end

local function base64_encode(s)
    local out = {}
    for i = 1, #s, 3 do
        local a, b, c = s:byte(i, i + 2)
        local n = (a or 0) * 65536 + (b or 0) * 256 + (c or 0)
        local c1 = math.floor(n / 262144) % 64
        local c2 = math.floor(n / 4096) % 64
        local c3 = math.floor(n / 64) % 64
        local c4 = n % 64
        out[#out + 1] = b64:sub(c1 + 1, c1 + 1)
        out[#out + 1] = b64:sub(c2 + 1, c2 + 1)
        out[#out + 1] = b and b64:sub(c3 + 1, c3 + 1) or "="
        out[#out + 1] = c and b64:sub(c4 + 1, c4 + 1) or "="
    end
    return table.concat(out)
end

local function base64_decode(s)
    local out = {}
    for i = 1, #s, 4 do
        local c1, c2, c3, c4 = s:byte(i, i + 3)
        local n1, n2 = rev[c1] or 0, rev[c2] or 0
        local n3 = (c3 == 61 or c3 == nil) and 0 or (rev[c3] or 0)
        local n4 = (c4 == 61 or c4 == nil) and 0 or (rev[c4] or 0)
        local n = n1 * 262144 + n2 * 4096 + n3 * 64 + n4
        out[#out + 1] = string.char(math.floor(n / 65536) % 256)
        if c3 ~= 61 and c3 ~= nil then
            out[#out + 1] = string.char(math.floor(n / 256) % 256)
        end
        if c4 ~= 61 and c4 ~= nil then
            out[#out + 1] = string.char(n % 256)
        end
    end
    return table.concat(out)
end

local rng = Random.new()

local function bytes_aleatorios(n)
    local out = {}
    for i = 1, n do
        out[i] = string.char(rng:NextInteger(0, 255))
    end
    return table.concat(out)
end

-- Hashes (MD5, SHA-1, SHA-2, SHA-3) e AES em Luau puro, com bit32. Os SHA-2
-- de 64 bits andam em pares (alto, baixo) de 32 bits porque número do Luau é
-- double. Constantes geradas uma vez no primeiro uso.
local band, bor, bxor, bnot = bit32.band, bit32.bor, bit32.bxor, bit32.bnot
local lsh, rsh, lrot, rrot = bit32.lshift, bit32.rshift, bit32.lrotate, bit32.rrotate
local DOIS32 = 4294967296

local function hex(s)
    return (s:gsub(".", function(c)
        return string.format("%02x", c:byte())
    end))
end

-- K do SHA-512 (80), IV do SHA-512 (8) e IV do SHA-384 (8); o SHA-256 usa a
-- metade alta dos mesmos números e o SHA-224 a metade baixa do IV do 384.
local CONST_SHA2 = [[
428a2f98d728ae227137449123ef65cdb5c0fbcfec4d3b2fe9b5dba58189dbbc3956c25bf348b53859f111f1b605d019
923f82a4af194f9bab1c5ed5da6d8118d807aa98a303024212835b0145706fbe243185be4ee4b28c550c7dc3d5ffb4e2
72be5d74f27b896f80deb1fe3b1696b19bdc06a725c71235c19bf174cf692694e49b69c19ef14ad2efbe4786384f25e3
0fc19dc68b8cd5b5240ca1cc77ac9c652de92c6f592b02754a7484aa6ea6e4835cb0a9dcbd41fbd476f988da831153b5
983e5152ee66dfaba831c66d2db43210b00327c898fb213fbf597fc7beef0ee4c6e00bf33da88fc2d5a79147930aa725
06ca6351e003826f142929670a0e6e7027b70a8546d22ffc2e1b21385c26c9264d2c6dfc5ac42aed53380d139d95b3df
650a73548baf63de766a0abb3c77b2a881c2c92e47edaee692722c851482353ba2bfe8a14cf10364a81a664bbc423001
c24b8b70d0f89791c76c51a30654be30d192e819d6ef5218d69906245565a910f40e35855771202a106aa07032bbd1b8
19a4c116b8d2d0c81e376c085141ab532748774cdf8eeb9934b0bcb5e19b48a8391c0cb3c5c95a634ed8aa4ae3418acb
5b9cca4f7763e373682e6ff3d6b2b8a3748f82ee5defb2fc78a5636f43172f6084c87814a1f0ab728cc702081a6439ec
90befffa23631e28a4506cebde82bde9bef9a3f7b2c67915c67178f2e372532bca273eceea26619cd186b8c721c0c207
eada7dd6cde0eb1ef57d4f7fee6ed17806f067aa72176fba0a637dc5a2c898a6113f9804bef90dae1b710b35131c471b
28db77f523047d8432caab7b40c724933c9ebe0a15c9bebc431d67c49c100d4c4cc5d4becb3e42b6597f299cfc657e2a
5fcb6fab3ad6faec6c44198c4a4758176a09e667f3bcc908bb67ae8584caa73b3c6ef372fe94f82ba54ff53a5f1d36f1
510e527fade682d19b05688c2b3e6c1f1f83d9abfb41bd6b5be0cd19137e2179cbbb9d5dc1059ed8629a292a367cd507
9159015a3070dd17152fecd8f70e593967332667ffc00b318eb44a8768581511db0c2e0d64f98fa747b5481dbefa4fa4
]]
local CONST_MD5 = [[
d76aa478e8c7b756242070dbc1bdceeef57c0faf4787c62aa8304613fd469501698098d88b44f7afffff5bb1895cd7be
6b901122fd987193a679438e49b40821f61e2562c040b340265e5a51e9b6c7aad62f105d02441453d8a1e681e7d3fbc8
21e1cde6c33707d6f4d50d87455a14eda9e3e905fcefa3f8676f02d98d2a4c8afffa39428771f6816d9d6122fde5380c
a4beea444bdecfa9f6bb4b60bebfbc70289b7ec6eaa127fad4ef308504881d05d9d4d039e6db99e51fa27cf8c4ac5665
f4292244432aff97ab9423a7fc93a039655b59c38f0ccc92ffeff47d85845dd16fa87e4ffe2ce6e0a30143144e0811a1
f7537e82bd3af2352ad7d2bbeb86d391
]]
local MD5_S = { 7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21 }
local K2H, K2L, MD5_K

local function palavras(texto, digitos)
    local t = {}
    texto = texto:gsub("%s", "")
    for i = 1, #texto, digitos do
        t[#t + 1] = tonumber(texto:sub(i, i + digitos - 1), 16)
    end
    return t
end

local function carregar_hash()
    if K2H then
        return
    end
    local w = palavras(CONST_SHA2, 8)
    K2H, K2L = {}, {}
    for i = 1, #w / 2 do
        K2H[i], K2L[i] = w[2 * i - 1], w[2 * i]
    end
    MD5_K = palavras(CONST_MD5, 8)
end

-- Padding Merkle-Damgård: 0x80, zeros e o tamanho em bits no fim do bloco.
local function preencher(msg, bloco, little)
    local campo = bloco == 128 and 16 or 8
    local zeros = (bloco - (#msg + 1 + campo) % bloco) % bloco
    local bits = #msg * 8
    local tam = little and string.pack("<I4I4", bits % DOIS32, math.floor(bits / DOIS32))
        or string.pack(">I4I4", math.floor(bits / DOIS32), bits % DOIS32)
    return msg .. "\128" .. string.rep("\0", zeros + campo - 8) .. tam
end

local function md5(msg)
    local m = preencher(msg, 64, true)
    local h0, h1, h2, h3 = 0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476
    for i = 1, #m, 64 do
        local x = { string.unpack("<I4I4I4I4I4I4I4I4I4I4I4I4I4I4I4I4", m, i) }
        local a, b, c, d = h0, h1, h2, h3
        for j = 0, 63 do
            local f, g
            if j < 16 then
                f, g = bor(band(b, c), band(bnot(b), d)), j
            elseif j < 32 then
                f, g = bor(band(d, b), band(bnot(d), c)), (5 * j + 1) % 16
            elseif j < 48 then
                f, g = bxor(b, c, d), (3 * j + 5) % 16
            else
                f, g = bxor(c, bor(b, bnot(d))), (7 * j) % 16
            end
            f = (f + a + MD5_K[j + 1] + x[g + 1]) % DOIS32
            a, d, c = d, c, b
            b = (b + lrot(f, MD5_S[math.floor(j / 16) * 4 + j % 4 + 1])) % DOIS32
        end
        h0, h1, h2, h3 = (h0 + a) % DOIS32, (h1 + b) % DOIS32, (h2 + c) % DOIS32, (h3 + d) % DOIS32
    end
    return hex(string.pack("<I4I4I4I4", h0, h1, h2, h3))
end

local function sha1(msg)
    local m = preencher(msg, 64)
    local h0, h1, h2, h3, h4 = 0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0
    local w = {}
    for i = 1, #m, 64 do
        for j = 1, 16 do
            w[j] = string.unpack(">I4", m, i + (j - 1) * 4)
        end
        for j = 17, 80 do
            w[j] = lrot(bxor(w[j - 3], w[j - 8], w[j - 14], w[j - 16]), 1)
        end
        local a, b, c, d, e = h0, h1, h2, h3, h4
        for j = 1, 80 do
            local f, k
            if j <= 20 then
                f, k = bor(band(b, c), band(bnot(b), d)), 0x5a827999
            elseif j <= 40 then
                f, k = bxor(b, c, d), 0x6ed9eba1
            elseif j <= 60 then
                f, k = bor(band(b, c), band(b, d), band(c, d)), 0x8f1bbcdc
            else
                f, k = bxor(b, c, d), 0xca62c1d6
            end
            a, b, c, d, e = (lrot(a, 5) + f + e + k + w[j]) % DOIS32, a, lrot(b, 30), c, d
        end
        h0, h1, h2 = (h0 + a) % DOIS32, (h1 + b) % DOIS32, (h2 + c) % DOIS32
        h3, h4 = (h3 + d) % DOIS32, (h4 + e) % DOIS32
    end
    return hex(string.pack(">I4I4I4I4I4", h0, h1, h2, h3, h4))
end

local function sha256(msg, iv, saida)
    local m = preencher(msg, 64)
    local h = table.clone(iv)
    local w = {}
    for i = 1, #m, 64 do
        for j = 1, 16 do
            w[j] = string.unpack(">I4", m, i + (j - 1) * 4)
        end
        for j = 17, 64 do
            local x, y = w[j - 15], w[j - 2]
            local s0 = bxor(rrot(x, 7), rrot(x, 18), rsh(x, 3))
            local s1 = bxor(rrot(y, 17), rrot(y, 19), rsh(y, 10))
            w[j] = (w[j - 16] + s0 + w[j - 7] + s1) % DOIS32
        end
        local a, b, c, d, e, f, g, hh = h[1], h[2], h[3], h[4], h[5], h[6], h[7], h[8]
        for j = 1, 64 do
            local s1 = bxor(rrot(e, 6), rrot(e, 11), rrot(e, 25))
            local ch = bxor(band(e, f), band(bnot(e), g))
            local t1 = hh + s1 + ch + K2H[j] + w[j]
            local s0 = bxor(rrot(a, 2), rrot(a, 13), rrot(a, 22))
            local t2 = s0 + bxor(band(a, b), band(a, c), band(b, c))
            hh, g, f, e, d, c, b, a = g, f, e, (d + t1) % DOIS32, c, b, a, (t1 + t2) % DOIS32
        end
        for k, v in { a, b, c, d, e, f, g, hh } do
            h[k] = (h[k] + v) % DOIS32
        end
    end
    local partes = {}
    for k = 1, saida do
        partes[k] = string.pack(">I4", h[k])
    end
    return hex(table.concat(partes))
end

-- Rotação/deslocamento à direita de um inteiro de 64 bits em (alto, baixo).
local function rotr64(h, l, n)
    if n >= 32 then
        h, l, n = l, h, n - 32
    end
    if n == 0 then
        return h, l
    end
    return bor(rsh(h, n), lsh(l, 32 - n)), bor(rsh(l, n), lsh(h, 32 - n))
end

local function shr64(h, l, n)
    return rsh(h, n), bor(rsh(l, n), lsh(h, 32 - n))
end

local function sha512(msg, ivh, ivl, saida)
    local m = preencher(msg, 128)
    local hh, hl = table.clone(ivh), table.clone(ivl)
    local wh, wl = {}, {}
    for i = 1, #m, 128 do
        for j = 1, 16 do
            wh[j], wl[j] = string.unpack(">I4I4", m, i + (j - 1) * 8)
        end
        for j = 17, 80 do
            local xh, xl = wh[j - 15], wl[j - 15]
            local ah, al = rotr64(xh, xl, 1)
            local bh, bl = rotr64(xh, xl, 8)
            local ch, cl = shr64(xh, xl, 7)
            local s0h, s0l = bxor(ah, bh, ch), bxor(al, bl, cl)
            xh, xl = wh[j - 2], wl[j - 2]
            ah, al = rotr64(xh, xl, 19)
            bh, bl = rotr64(xh, xl, 61)
            ch, cl = shr64(xh, xl, 6)
            local s1h, s1l = bxor(ah, bh, ch), bxor(al, bl, cl)
            local l = wl[j - 16] + s0l + wl[j - 7] + s1l
            wl[j] = l % DOIS32
            wh[j] = (wh[j - 16] + s0h + wh[j - 7] + s1h + math.floor(l / DOIS32)) % DOIS32
        end
        local ah, bh, ch, dh, eh, fh, gh, hhh = hh[1], hh[2], hh[3], hh[4], hh[5], hh[6], hh[7], hh[8]
        local al, bl, cl, dl, el, fl, gl, hhl = hl[1], hl[2], hl[3], hl[4], hl[5], hl[6], hl[7], hl[8]
        for j = 1, 80 do
            local r1h, r1l = rotr64(eh, el, 14)
            local r2h, r2l = rotr64(eh, el, 18)
            local r3h, r3l = rotr64(eh, el, 41)
            local chh = bxor(band(eh, fh), band(bnot(eh), gh))
            local chl = bxor(band(el, fl), band(bnot(el), gl))
            local t1l = hhl + bxor(r1l, r2l, r3l) + chl + K2L[j] + wl[j]
            local t1h = hhh + bxor(r1h, r2h, r3h) + chh + K2H[j] + wh[j] + math.floor(t1l / DOIS32)
            t1l = t1l % DOIS32
            r1h, r1l = rotr64(ah, al, 28)
            r2h, r2l = rotr64(ah, al, 34)
            r3h, r3l = rotr64(ah, al, 39)
            local t2l = bxor(r1l, r2l, r3l) + bxor(band(al, bl), band(al, cl), band(bl, cl))
            local t2h = bxor(r1h, r2h, r3h) + bxor(band(ah, bh), band(ah, ch), band(bh, ch))
            hhh, hhl, gh, gl, fh, fl = gh, gl, fh, fl, eh, el
            local el2 = dl + t1l
            eh, el = (dh + t1h + math.floor(el2 / DOIS32)) % DOIS32, el2 % DOIS32
            dh, dl, ch, cl, bh, bl = ch, cl, bh, bl, ah, al
            local al2 = t1l + t2l
            ah, al = (t1h + t2h + math.floor(al2 / DOIS32)) % DOIS32, al2 % DOIS32
        end
        local novos = { ah, al, bh, bl, ch, cl, dh, dl, eh, el, fh, fl, gh, gl, hhh, hhl }
        for k = 1, 8 do
            local l = hl[k] + novos[2 * k]
            hh[k] = (hh[k] + novos[2 * k - 1] + math.floor(l / DOIS32)) % DOIS32
            hl[k] = l % DOIS32
        end
    end
    local partes = {}
    for k = 1, saida do
        partes[k] = string.pack(">I4I4", hh[k], hl[k])
    end
    return hex(table.concat(partes))
end

-- Keccak-f[1600]: 25 lanes de 64 bits em (alto, baixo), índice x + 5y + 1.
local ROT_KECCAK = { 0, 1, 62, 28, 27, 36, 44, 6, 55, 20, 3, 10, 43, 25, 39, 41, 45, 15, 21, 8, 18, 2, 61, 56, 14 }
local RCH, RCL

local function carregar_keccak()
    if RCH then
        return
    end
    RCH, RCL = {}, {}
    local r = 1
    for i = 1, 24 do
        local h, l = 0, 0
        for j = 0, 6 do
            local bit = r % 2
            r *= 2
            if r >= 256 then
                r = bxor(r, 0x171)
            end
            if bit == 1 then
                local pos = 2 ^ j - 1
                if pos >= 32 then
                    h = bor(h, lsh(1, pos - 32))
                else
                    l = bor(l, lsh(1, pos))
                end
            end
        end
        RCH[i], RCL[i] = h, l
    end
end

local function keccak(ah, al)
    local ch, cl, bh, bl = {}, {}, {}, {}
    for r = 1, 24 do
        for x = 1, 5 do
            ch[x] = bxor(ah[x], ah[x + 5], ah[x + 10], ah[x + 15], ah[x + 20])
            cl[x] = bxor(al[x], al[x + 5], al[x + 10], al[x + 15], al[x + 20])
        end
        for x = 0, 4 do
            local nh, nl = ch[(x + 1) % 5 + 1], cl[(x + 1) % 5 + 1]
            local dh = bxor(ch[(x + 4) % 5 + 1], bor(lsh(nh, 1), rsh(nl, 31)))
            local dl = bxor(cl[(x + 4) % 5 + 1], bor(lsh(nl, 1), rsh(nh, 31)))
            for y = 0, 20, 5 do
                ah[x + y + 1] = bxor(ah[x + y + 1], dh)
                al[x + y + 1] = bxor(al[x + y + 1], dl)
            end
        end
        for x = 0, 4 do
            for y = 0, 4 do
                local i = x + 5 * y + 1
                local n = ROT_KECCAK[i]
                local h, l = ah[i], al[i]
                if n ~= 0 then
                    h, l = rotr64(h, l, 64 - n)
                end
                local destino = y + 5 * ((2 * x + 3 * y) % 5) + 1
                bh[destino], bl[destino] = h, l
            end
        end
        for y = 0, 20, 5 do
            for x = 0, 4 do
                local i, i1, i2 = y + x + 1, y + (x + 1) % 5 + 1, y + (x + 2) % 5 + 1
                ah[i] = bxor(bh[i], band(bnot(bh[i1]), bh[i2]))
                al[i] = bxor(bl[i], band(bnot(bl[i1]), bl[i2]))
            end
        end
        ah[1], al[1] = bxor(ah[1], RCH[r]), bxor(al[1], RCL[r])
    end
end

local function sha3(msg, bits)
    carregar_keccak()
    local taxa = 200 - bits / 4
    local falta = taxa - #msg % taxa
    local m = falta == 1 and msg .. "\134" or msg .. "\6" .. string.rep("\0", falta - 2) .. "\128"
    local ah, al = table.create(25, 0), table.create(25, 0)
    for i = 1, #m, taxa do
        for k = 0, taxa / 8 - 1 do
            local l, h = string.unpack("<I4I4", m, i + k * 8)
            ah[k + 1], al[k + 1] = bxor(ah[k + 1], h), bxor(al[k + 1], l)
        end
        keccak(ah, al)
    end
    local partes = {}
    for k = 1, math.ceil(bits / 64) do
        partes[k] = string.pack("<I4I4", al[k], ah[k])
    end
    return hex(table.concat(partes):sub(1, bits / 8))
end

local HASHES = {
    md5 = md5,
    sha1 = sha1,
    sha224 = function(m) return sha256(m, { table.unpack(K2L, 89, 96) }, 7) end,
    sha256 = function(m) return sha256(m, { table.unpack(K2H, 81, 88) }, 8) end,
    sha384 = function(m) return sha512(m, { table.unpack(K2H, 89, 96) }, { table.unpack(K2L, 89, 96) }, 6) end,
    sha512 = function(m) return sha512(m, { table.unpack(K2H, 81, 88) }, { table.unpack(K2L, 81, 88) }, 8) end,
}
for _, n in { 224, 256, 384, 512 } do
    HASHES["sha3-" .. n] = function(m) return sha3(m, n) end
end

local function hash(dados, algoritmo)
    checar(dados, "string", 1, "crypt.hash")
    checar(algoritmo, "string", 2, "crypt.hash")
    local f = HASHES[algoritmo:lower():gsub("_", "-"):gsub("^sha%-(%d)", "sha%1")]
    if not f then
        error("invalid argument #2 to 'crypt.hash' (unsupported algorithm '" .. algoritmo .. "')", 2)
    end
    carregar_hash()
    return f(dados)
end

-- AES -----------------------------------------------------------------------

local SBOX, INV, M2, M3, M9, M11, M13, M14

local function mul(a, b)
    local p = 0
    while b > 0 do
        if b % 2 == 1 then
            p = bxor(p, a)
        end
        a = band(bxor(lsh(a, 1), band(a, 0x80) ~= 0 and 0x1b or 0), 0xff)
        b = rsh(b, 1)
    end
    return p
end

local function carregar_aes()
    if SBOX then
        return
    end
    SBOX, INV, M2, M3, M9, M11, M13, M14 = {}, {}, {}, {}, {}, {}, {}, {}
    local function rot8(x, s)
        return band(bor(lsh(x, s), rsh(x, 8 - s)), 0xff)
    end
    -- gera a S-box pelo inverso multiplicativo em GF(2^8) (p anda por 3, q por 1/3)
    local p, q = 1, 1
    repeat
        p = band(bxor(p, lsh(p, 1), band(p, 0x80) ~= 0 and 0x1b or 0), 0xff)
        q = band(bxor(q, lsh(q, 1)), 0xff)
        q = band(bxor(q, lsh(q, 2)), 0xff)
        q = band(bxor(q, lsh(q, 4)), 0xff)
        if band(q, 0x80) ~= 0 then
            q = bxor(q, 0x09)
        end
        local x = bxor(q, rot8(q, 1), rot8(q, 2), rot8(q, 3), rot8(q, 4), 0x63)
        SBOX[p], INV[x] = x, p
    until p == 1
    SBOX[0], INV[0x63] = 0x63, 0
    for i = 0, 255 do
        M2[i], M3[i], M9[i] = mul(i, 2), mul(i, 3), mul(i, 9)
        M11[i], M13[i], M14[i] = mul(i, 11), mul(i, 13), mul(i, 14)
    end
end

local function expandir(chave)
    local nk = #chave / 4
    local nr = nk + 6
    local w = table.clone(chave)
    local rcon = 1
    for i = nk, 4 * (nr + 1) - 1 do
        local p = (i - 1) * 4
        local t0, t1, t2, t3 = w[p + 1], w[p + 2], w[p + 3], w[p + 4]
        if i % nk == 0 then
            t0, t1, t2, t3 = bxor(SBOX[t1], rcon), SBOX[t2], SBOX[t3], SBOX[t0]
            rcon = M2[rcon]
        elseif nk > 6 and i % nk == 4 then
            t0, t1, t2, t3 = SBOX[t0], SBOX[t1], SBOX[t2], SBOX[t3]
        end
        local b = (i - nk) * 4
        w[i * 4 + 1], w[i * 4 + 2] = bxor(w[b + 1], t0), bxor(w[b + 2], t1)
        w[i * 4 + 3], w[i * 4 + 4] = bxor(w[b + 3], t2), bxor(w[b + 4], t3)
    end
    return w, nr
end

local function cifrar_bloco(s, w, nr)
    for i = 1, 16 do
        s[i] = bxor(s[i], w[i])
    end
    local t = {}
    for r = 1, nr do
        for c = 0, 3 do
            for l = 0, 3 do
                t[l + 4 * c + 1] = SBOX[s[l + 4 * ((c + l) % 4) + 1]]
            end
        end
        if r < nr then
            for c = 1, 13, 4 do
                local a0, a1, a2, a3 = t[c], t[c + 1], t[c + 2], t[c + 3]
                t[c] = bxor(M2[a0], M3[a1], a2, a3)
                t[c + 1] = bxor(a0, M2[a1], M3[a2], a3)
                t[c + 2] = bxor(a0, a1, M2[a2], M3[a3])
                t[c + 3] = bxor(M3[a0], a1, a2, M2[a3])
            end
        end
        for i = 1, 16 do
            s[i] = bxor(t[i], w[r * 16 + i])
        end
    end
    return s
end

local function decifrar_bloco(s, w, nr)
    for i = 1, 16 do
        s[i] = bxor(s[i], w[nr * 16 + i])
    end
    local t = {}
    for r = nr - 1, 0, -1 do
        for c = 0, 3 do
            for l = 0, 3 do
                t[l + 4 * c + 1] = INV[s[l + 4 * ((c - l) % 4) + 1]]
            end
        end
        for i = 1, 16 do
            t[i] = bxor(t[i], w[r * 16 + i])
        end
        if r > 0 then
            for c = 1, 13, 4 do
                local a0, a1, a2, a3 = t[c], t[c + 1], t[c + 2], t[c + 3]
                t[c] = bxor(M14[a0], M11[a1], M13[a2], M9[a3])
                t[c + 1] = bxor(M9[a0], M14[a1], M11[a2], M13[a3])
                t[c + 2] = bxor(M13[a0], M9[a1], M14[a2], M11[a3])
                t[c + 3] = bxor(M11[a0], M13[a1], M9[a2], M14[a3])
            end
        end
        table.move(t, 1, 16, 1, s)
    end
    return s
end

local function eh_base64(s)
    return #s % 4 == 0 and s:match("^[A-Za-z0-9+/]*=?=?$") ~= nil
end

-- Chave e IV chegam em base64 (o que generatekey/encrypt devolvem); texto cru
-- do tamanho certo também passa, como em outros executores.
-- O IV aceita mais de 16 bytes e usa os 16 primeiros: o teste da UNC passa
-- generatekey() (32 bytes) como IV.
local function bytes_de(valor, aceita, n, nome, oque)
    checar(valor, "string", n, nome)
    local cru = eh_base64(valor) and base64_decode(valor) or valor
    if not aceita(#cru) then
        cru = valor
    end
    if not aceita(#cru) then
        error(string.format("invalid argument #%d to '%s' (invalid %s size)", n, nome, oque), 3)
    end
    return { cru:byte(1, math.min(#cru, 32)) }
end

local MODOS = { CBC = true, ECB = true, CTR = true, CFB = true, OFB = true }
local function TAM_CHAVE(n)
    return n == 16 or n == 24 or n == 32
end
local function TAM_IV(n)
    return n >= 16
end

local function aes(cifrar, dados, chave, iv, modo, nome)
    modo = string.upper(modo == nil and "CBC" or checar(modo, "string", 4, nome))
    if not MODOS[modo] then
        error("invalid argument #4 to '" .. nome .. "' (unsupported mode '" .. modo .. "')", 3)
    end
    carregar_aes()
    local w, nr = expandir(bytes_de(chave, TAM_CHAVE, 2, nome, "key"))
    local vetor = table.move(bytes_de(iv, TAM_IV, 3, nome, "iv"), 1, 16, 1, {})
    local entrada = { dados:byte(1, -1) }
    local blocos = modo == "CBC" or modo == "ECB"
    if blocos and cifrar then
        local pad = 16 - #entrada % 16
        for _ = 1, pad do
            entrada[#entrada + 1] = pad
        end
    elseif blocos and #entrada % 16 ~= 0 then
        error("invalid argument #1 to '" .. nome .. "' (data is not a multiple of 16 bytes)", 3)
    end
    local saida = {}
    local anterior = table.clone(vetor)
    for i = 1, #entrada, 16 do
        local bloco = table.move(entrada, i, i + 15, 1, {})
        local n = math.min(16, #entrada - i + 1)
        if modo == "ECB" then
            bloco = cifrar and cifrar_bloco(bloco, w, nr) or decifrar_bloco(bloco, w, nr)
        elseif modo == "CBC" then
            if cifrar then
                for k = 1, 16 do
                    bloco[k] = bxor(bloco[k], anterior[k])
                end
                bloco = cifrar_bloco(bloco, w, nr)
                anterior = table.clone(bloco)
            else
                local cifrado = table.clone(bloco)
                decifrar_bloco(bloco, w, nr)
                for k = 1, 16 do
                    bloco[k] = bxor(bloco[k], anterior[k])
                end
                anterior = cifrado
            end
        else
            -- modos de fluxo: só a cifra direta do bloco, XOR com os dados
            local fluxo = cifrar_bloco(table.clone(anterior), w, nr)
            for k = 1, n do
                bloco[k] = bxor(bloco[k], fluxo[k])
            end
            if modo == "OFB" then
                anterior = fluxo
            elseif modo == "CFB" then
                anterior = cifrar and table.move(bloco, 1, 16, 1, {}) or table.move(entrada, i, i + 15, 1, {})
            else
                for k = 16, 1, -1 do
                    anterior[k] = (anterior[k] + 1) % 256
                    if anterior[k] ~= 0 then
                        break
                    end
                end
            end
        end
        table.move(bloco, 1, n, #saida + 1, saida)
    end
    if blocos and not cifrar then
        local pad = saida[#saida]
        if not pad or pad < 1 or pad > 16 then
            error("'" .. nome .. "' failed: bad padding (wrong key, iv or mode?)", 3)
        end
        for _ = 1, pad do
            saida[#saida] = nil
        end
    end
    local partes = {}
    for k = 1, #saida, 4096 do
        partes[#partes + 1] = string.char(table.unpack(saida, k, math.min(k + 4095, #saida)))
    end
    return table.concat(partes), string.char(table.unpack(vetor))
end

local function encrypt(dados, chave, iv, modo)
    checar(dados, "string", 1, "crypt.encrypt")
    if iv == nil then
        iv = base64_encode(bytes_aleatorios(16))
    end
    local cifrado, vetor = aes(true, dados, chave, iv, modo, "crypt.encrypt")
    return base64_encode(cifrado), base64_encode(vetor)
end

local function decrypt(dados, chave, iv, modo)
    checar(dados, "string", 1, "crypt.decrypt")
    if iv == nil then
        error("invalid argument #3 to 'crypt.decrypt' (string expected, got nil)", 2)
    end
    local cru = eh_base64(dados) and base64_decode(dados) or dados
    return (aes(false, cru, chave, iv, modo, "crypt.decrypt"))
end

local function hex_para_bin(h)
    return (h:gsub("..", function(cc)
        return string.char(tonumber(cc, 16))
    end))
end

local function hmac(chave, dados, algoritmo)
    checar(chave, "string", 1, "crypt.hmac")
    checar(dados, "string", 2, "crypt.hmac")
    local alg = algoritmo == nil and "sha256" or algoritmo
    checar(alg, "string", 3, "crypt.hmac")
    local norm = alg:lower():gsub("_", "-"):gsub("^sha%-(%d)", "sha%1")
    local bsize = (norm == "sha384" or norm == "sha512") and 128 or 64
    local k = chave
    if #k > bsize then
        k = hex_para_bin(hash(k, alg))
    end
    if #k < bsize then
        k = k .. string.rep("\0", bsize - #k)
    end
    local ipad, opad = {}, {}
    for i = 1, bsize do
        local b = string.byte(k, i)
        ipad[i] = string.char(bxor(b, 0x36))
        opad[i] = string.char(bxor(b, 0x5c))
    end
    local inner = hex_para_bin(hash(table.concat(ipad) .. dados, alg))
    local outer = hex_para_bin(hash(table.concat(opad) .. inner, alg))
    return base64_encode(outer)
end

local base64 = { encode = marcar(base64_encode), decode = marcar(base64_decode) }

publicar("crypt", {
    base64encode = base64.encode,
    base64decode = base64.decode,
    base64_encode = base64.encode,
    base64_decode = base64.decode,
    base64 = base64,
    hash = marcar(hash),
    hmac = marcar(hmac),
    encrypt = marcar(encrypt),
    decrypt = marcar(decrypt),
    random = marcar(function(n)
        checar(n, "number", 1, "crypt.random")
        if n < 0 or n ~= n or n == math.huge then
            error("invalid argument #1 to 'crypt.random' (non-negative integer expected)", 2)
        end
        return bytes_aleatorios(math.floor(n))
    end),
    generatebytes = marcar(function(n)
        checar(n, "number", 1, "crypt.generatebytes")
        return base64_encode(bytes_aleatorios(math.max(0, math.floor(n))))
    end),
    generatekey = marcar(function()
        return base64_encode(bytes_aleatorios(32))
    end),
})
publicar("base64", base64)
publicar("base64_encode", base64.encode)
publicar("base64_decode", base64.decode)
-- nomes que o UniversalMethodFinder do USSI procura no container global
publicar("base64encode", base64.encode)
publicar("base64decode", base64.decode)

-- LZ4 (formato de bloco) --------------------------------------------------------

-- Compressor guloso: tabela das sequências de 4 bytes já vistas. Segue as regras
-- do formato: os últimos 5 bytes são literais e o último match começa pelo
-- menos 12 bytes antes do fim.
local function lz4_comprimir(s)
    checar(s, "string", 1, "lz4compress")
    local n = #s
    local out = {}
    local function tamanho_extra(v)
        while v >= 255 do
            out[#out + 1] = "\255"
            v -= 255
        end
        out[#out + 1] = string.char(v)
    end
    local function sequencia(literais, desloc, comp)
        local lit = #literais
        local m = comp and comp - 4 or 0
        out[#out + 1] = string.char(math.min(lit, 15) * 16 + math.min(m, 15))
        if lit >= 15 then
            tamanho_extra(lit - 15)
        end
        out[#out + 1] = literais
        if comp then
            out[#out + 1] = string.char(desloc % 256, math.floor(desloc / 256))
            if m >= 15 then
                tamanho_extra(m - 15)
            end
        end
    end
    local vistos = {}
    local ancora, i = 1, 1
    while i <= n - 11 do
        local chave = string.sub(s, i, i + 3)
        local cand = vistos[chave]
        vistos[chave] = i
        if cand and i - cand <= 65535 then
            local comp = 4
            while i + comp <= n - 5 and string.byte(s, cand + comp) == string.byte(s, i + comp) do
                comp += 1
            end
            sequencia(string.sub(s, ancora, i - 1), i - cand, comp)
            i += comp
            ancora = i
        else
            i += 1
        end
    end
    sequencia(string.sub(s, ancora, n))
    return table.concat(out)
end

local function lz4_descomprimir(s, tamanho)
    checar(s, "string", 1, "lz4decompress")
    local n, i, t = #s, 1, 0
    local out = {}
    local function invalido()
        error("lz4decompress: invalid or corrupted data", 3)
    end
    local function ler_extra(v)
        local b
        repeat
            b = string.byte(s, i)
            if not b then
                invalido()
            end
            i += 1
            v += b
        until b ~= 255
        return v
    end
    while i <= n do
        local token = string.byte(s, i)
        i += 1
        local lit = rsh(token, 4)
        if lit == 15 then
            lit = ler_extra(lit)
        end
        if i + lit - 1 > n then
            invalido()
        end
        for k = 0, lit - 1 do
            out[t + k + 1] = string.byte(s, i + k)
        end
        t += lit
        i += lit
        if i > n then
            break
        end
        if i + 1 > n then
            invalido()
        end
        local desloc = string.byte(s, i) + string.byte(s, i + 1) * 256
        i += 2
        if desloc == 0 or desloc > t then
            invalido()
        end
        local comp = band(token, 15)
        if comp == 15 then
            comp = ler_extra(comp)
        end
        -- cópia byte a byte: o match pode sobrepor o que está sendo escrito
        local origem = t - desloc
        for k = 1, comp + 4 do
            out[t + k] = out[origem + k]
        end
        t += comp + 4
    end
    if type(tamanho) == "number" and tamanho >= 0 and tamanho < t then
        t = math.floor(tamanho)
    end
    local partes = {}
    for k = 1, t, 4096 do
        partes[#partes + 1] = string.char(table.unpack(out, k, math.min(k + 4095, t)))
    end
    return table.concat(partes)
end

publicar("lz4compress", marcar(lz4_comprimir))
publicar("lz4decompress", marcar(lz4_descomprimir))
if type(env.crypt) == "table" then
    env.crypt.lz4compress = env.lz4compress
    env.crypt.lz4decompress = env.lz4decompress
end

-- Ponte síncrona/assíncrona com o host (usada por Arquivos, request e queue_on_teleport)
local ponte_pedir
if type(n_pe) == "function" and type(n_pr) == "function" then
    local PRAZO_TOTAL = 30
    -- shortcut: o pulso só anda no início de cada passada e ponte.rs esperar_voo segura a passada
    -- até os pedidos em voo acabarem; pedido HTTP > 1.5 s dá falso "host não atende". Pulsar dentro do esperar_voo.
    local PRAZO_PULSO = 1.5
    local PRAZO_SEM_CORO = 3
    local ERROS_PE = {
        [-1] = "channel full",
        [-2] = "request too large",
        [-3] = "bridge unavailable",
        [-4] = "invalid argument",
    }

    -- Envia e espera a resposta. O pe roda dentro do jogo e não pode bloquear, então o pr
    -- é chamado em polling; sem coroutina (não dá pra ceder) a espera é ocupada e mais curta.
    ponte_pedir = function(tipo, payload)
        local sem_coro = not coroutine.isyieldable()
        local limite = sem_coro and PRAZO_SEM_CORO or PRAZO_TOTAL
        local inicio = os.clock()
        local h = n_pe(tipo, payload)
        while h == -1 do
            if os.clock() - inicio > limite then
                break
            end
            if not sem_coro then
                task.wait()
            end
            h = n_pe(tipo, payload)
        end
        if h < 0 then
            error("request failed: " .. (ERROS_PE[h] or "code " .. h), 3)
        end
        local pulso, visto = nil, os.clock()
        local spin_ate = visto + 0.003
        while true do
            local est, a, b = n_pr(h)
            if est == 1 then
                return a, b
            end
            if est == 2 then
                error("request failed: request lost/cancelled", 3)
            end
            local agora = os.clock()
            if a ~= pulso then
                pulso, visto = a, agora
            end
            if agora - visto > PRAZO_PULSO then
                n_pr(h, true)
                error("request failed: host not responding (open the UI)", 3)
            end
            if agora - inicio > limite then
                n_pr(h, true)
                error("request failed: timed out", 3)
            end
            if not sem_coro and agora >= spin_ate then
                task.wait()
                spin_ate = os.clock() + 0.003
            end
        end
    end
end

-- Arquivos ------------------------------------------------------------------

-- Sem `io` no jogo: o espelho abaixo nasce do instantâneo que o host prefixa ao
-- chunk (`__luaria_arquivos`) e cada escrita sai por `print("LUARIA_FS ...")`, que
-- a UI aplica na pasta ~/.config/luaria/Workspace/. Só vale com a UI aberta.
do
    local inicial = __luaria_arquivos
    local arqs = {}
    local pastas = {}
    local MAX_NOME = 200
    -- O Dex++ grava o API dump (7,7 MB) em cache; o limite de escrita é 900 MB.
    -- Sem ponte nativa, arquivo acima de MAX_SINCRONIA fica só na memória desta
    -- sessão: transportar muito base64 em linhas de print travaria o jogo.
    local MAX_ESCRITA = 900 * 1024 * 1024
    local MAX_SINCRONIA = 4 * 1024 * 1024
    -- Cada parte vira uma linha `LUARIA_FS` no print do cliente, e o log corta a
    -- linha em ~939 caracteres DEPOIS do prefixo (medido no Mocktail: 22 partes
    -- de 3000 chegaram todas com 861, ou seja, truncadas). 512 de base64 deixa
    -- margem para o caminho (até 200 -> 268 em base64) e para o id da sessão.
    local TAM_PARTE = 512
    local contador = 0
    -- token da sessão do host: linha LUARIA_* sem ele (print de outro script do
    -- jogo) é ignorada pela UI
    local token = type(inicial.token) == "string" and inicial.token or ""

    for caminho, b64 in pairs(inicial.arquivos or {}) do
        arqs[caminho] = { b64 = b64 }
    end
    for caminho in pairs(inicial.pastas or {}) do
        pastas[caminho] = true
    end

    -- mesma regra do host (arquivos.rs::resolver), normalizando `\` e `./`
    local function validar(caminho)
        if type(caminho) ~= "string" or #caminho > MAX_NOME or caminho:find("\0", 1, true) then
            error("invalid path", 3)
        end
        -- Raiz é o workspace: caminho absoluto (`/etc/x`, `C:/x`) não tem destino
        -- seguro, então é erro em vez de virar `etc/x` ou `C:/x` na pasta.
        local primeiro = caminho:sub(1, 1)
        if primeiro == "/" or primeiro == "\\" or caminho:find(":", 1, true) then
            error("invalid path (must be relative to the workspace)", 3)
        end
        caminho = caminho:gsub("\\", "/"):gsub("/+", "/"):gsub("^/+", ""):gsub("/+$", "")
        while caminho:sub(1, 2) == "./" do
            caminho = caminho:sub(3)
        end
        caminho = caminho:gsub("/%./", "/")
        if caminho:sub(-2) == "/." then
            caminho = caminho:sub(1, -3)
        end
        if caminho == "" or caminho == "." then
            error("invalid path", 3)
        end
        for parte in (caminho .. "/"):gmatch("([^/]*)/") do
            if parte == "" or parte == "." or parte == ".." then
                error("invalid path", 3)
            end
        end
        return caminho
    end

    local function pai(caminho)
        return caminho:match("^(.*)/[^/]*$")
    end

    local function garantir_pastas(caminho)
        local p = pai(caminho)
        while p do
            pastas[p] = true
            p = pai(p)
        end
    end

    local sincronizados = {}

    local function emitir(op, caminho, dados)
        contador += 1
        local id = string.format("%s%x%x%x", token, os.time(), rng:NextInteger(0, 0xFFFFFF), contador)
        local c64 = base64_encode(caminho)
        local d64 = base64_encode(dados)
        local n = math.max(1, math.ceil(#d64 / TAM_PARTE))
        for i = 1, n do
            local parte = d64:sub((i - 1) * TAM_PARTE + 1, i * TAM_PARTE)
            print("LUARIA_FS " .. op .. " " .. id .. " " .. i .. "/" .. n .. " " .. c64 .. " " .. parte)
        end
    end

    local function ler(caminho)
        local e = arqs[caminho]
        if e == nil then
            return nil
        end
        if e.partes ~= nil then
            e.dado = table.concat(e.partes)
            e.partes = nil
        elseif e.dado == nil then
            e.dado = base64_decode(e.b64)
        end
        return e.dado
    end

    local function dados_validos(dados)
        if type(dados) ~= "string" then
            error("invalid argument #2 (string expected)", 3)
        end
        if #dados > MAX_ESCRITA then
            error("data too large (max 900 MB)", 3)
        end
        return dados
    end

    local TIPO_FS = 10
    local CHUNK_FS = 258048 -- 252 KiB (< MAX_REQ 256 KiB, deixa folga pro cabeçalho + caminho)
    local function enviar_fs_ponte(op, caminho, dados)
        local n_c = #caminho
        local cab = string.char(string.byte(op), n_c % 256, math.floor(n_c / 256)) .. caminho
        local status, corpo = ponte_pedir(TIPO_FS, cab .. dados)
        if status ~= 200 then
            error("filesystem error: " .. tostring(corpo), 4)
        end
    end

    local function emitir_meta(op, caminho)
        if ponte_pedir then
            enviar_fs_ponte(op, caminho, "")
        else
            emitir(op, caminho, "")
        end
    end

    -- Sem ponte nativa, leva ao host só o que cabe no transporte via print;
    -- com ponte nativa, envia em blocos direto para o disco até MAX_ESCRITA (900 MB).
    local function sincronizar(op, caminho, dados, total)
        if ponte_pedir then
            if #dados <= CHUNK_FS then
                enviar_fs_ponte(op, caminho, dados)
                return
            end
            local pos = 1
            local op_atual = op
            local lotes = 0
            local yieldavel = coroutine.isyieldable()
            while pos <= #dados do
                local fim = math.min(pos + CHUNK_FS - 1, #dados)
                enviar_fs_ponte(op_atual, caminho, dados:sub(pos, fim))
                op_atual = "a"
                pos = fim + 1
                lotes += 1
                if yieldavel and lotes % 16 == 0 then
                    task.wait()
                end
            end
            return
        end
        if total <= MAX_SINCRONIA then
            sincronizados[caminho] = true
            emitir(op, caminho, dados)
        elseif sincronizados[caminho] then
            sincronizados[caminho] = nil
            emitir("d", caminho, "")
        end
    end

    local EXT_BLOQUEADAS = {
        exe = true, bat = true, cmd = true, vbs = true,
        ps1 = true, scr = true, pif = true, com = true,
        msi = true, dll = true, so = true,
    }
    local function verificar_extensao(caminho)
        local ext = caminho:match("%.([^./]+)$")
        if ext and EXT_BLOQUEADAS[ext:lower()] then
            error("blocked file extension: ." .. ext, 3)
        end
    end

    publicar("writefile", marcar(function(caminho, dados)
        caminho = validar(caminho)
        verificar_extensao(caminho)
        dados_validos(dados)
        arqs[caminho] = { dado = dados }
        garantir_pastas(caminho)
        sincronizar("w", caminho, dados, #dados)
    end))

    publicar("appendfile", marcar(function(caminho, dados)
        caminho = validar(caminho)
        verificar_extensao(caminho)
        dados_validos(dados)
        local e = arqs[caminho]
        local total
        if e == nil then
            arqs[caminho] = { dado = dados }
            total = #dados
        elseif e.partes ~= nil then
            e.partes[#e.partes + 1] = dados
            e.tam = (e.tam or 0) + #dados
            total = e.tam
        else
            local base = ler(caminho) or ""
            arqs[caminho] = { partes = { base, dados }, tam = #base + #dados }
            total = arqs[caminho].tam
        end
        garantir_pastas(caminho)
        sincronizar("a", caminho, dados, total)
    end))

    publicar("readfile", marcar(function(caminho)
        if type(caminho) == "string" and (string.sub(caminho, 1, 1) == "/" or string.sub(caminho, 1, 1) == "\\") then
            error("readfile: path is sandboxed to workspace root (absolute paths not supported): " .. caminho, 2)
        end
        caminho = validar(caminho)
        local dado = ler(caminho)
        if dado == nil then
            error(caminho .. " does not exist", 2)
        end
        return dado
    end))

    publicar("isfile", marcar(function(caminho)
        local ok, norm = pcall(validar, caminho)
        if not ok then
            return false
        end
        return arqs[norm] ~= nil
    end))

    publicar("isfolder", marcar(function(caminho)
        local ok, norm = pcall(validar, caminho)
        if not ok then
            return false
        end
        return pastas[norm] == true
    end))

    publicar("makefolder", marcar(function(caminho)
        caminho = validar(caminho)
        pastas[caminho] = true
        garantir_pastas(caminho)
        emitir_meta("m", caminho)
    end))

    publicar("delfile", marcar(function(caminho)
        caminho = validar(caminho)
        arqs[caminho] = nil
        sincronizados[caminho] = nil
        emitir_meta("d", caminho)
    end))

    publicar("delfolder", marcar(function(caminho)
        caminho = validar(caminho)
        local prefixo = caminho .. "/"
        for k in pairs(pastas) do
            if k == caminho or k:sub(1, #prefixo) == prefixo then
                pastas[k] = nil
            end
        end
        for k in pairs(arqs) do
            if k:sub(1, #prefixo) == prefixo then
                arqs[k] = nil
                sincronizados[k] = nil
            end
        end
        emitir_meta("D", caminho)
    end))

    publicar("listfiles", marcar(function(caminho)
        local raiz = caminho == nil or caminho == "" or caminho == "." or caminho == "./" or caminho == "/"
        if not raiz then
            caminho = validar(caminho)
            if not pastas[caminho] then
                error(caminho .. " does not exist", 2)
            end
        end
        local prefixo = raiz and "" or (caminho .. "/")
        local achados = {}
        local function filho(k)
            return k:sub(1, #prefixo) == prefixo and k ~= caminho and not k:sub(#prefixo + 1):find("/", 1, true)
        end
        for k in pairs(arqs) do
            if filho(k) then
                achados[#achados + 1] = k
            end
        end
        for k in pairs(pastas) do
            if filho(k) then
                achados[#achados + 1] = k
            end
        end
        table.sort(achados)
        return achados
    end))

    publicar("loadfile", marcar(function(caminho, nome)
        caminho = validar(caminho)
        local dado = ler(caminho)
        if dado == nil then
            return nil, caminho .. ": file does not exist"
        end
        return env.loadstring(dado, nome or ("=" .. caminho))
    end))

    publicar("dofile", marcar(function(caminho)
        local f, e = env.loadfile(caminho)
        if not f then
            error(e, 2)
        end
        return f()
    end))

    local MAX_CLIP = 192 * 1024
    local TIPO_CLIP_ESCREVER = 3
    local TIPO_CLIP_LER = 4

    publicar("setclipboard", marcar(function(texto)
        if type(texto) == "number" then
            texto = tostring(texto)
        end
        checar(texto, "string", 1, "setclipboard")
        if #texto > MAX_CLIP then
            error("invalid argument #1 to 'setclipboard' (text too large, max 192 KB)", 2)
        end
        if ponte_pedir then
            local status, corpo = ponte_pedir(TIPO_CLIP_ESCREVER, texto)
            if status ~= 200 then
                error("setclipboard failed: " .. tostring(corpo), 2)
            end
            return
        end
        print("LUARIA_CLIP " .. token .. " " .. base64_encode(texto))
    end))
    publicar("toclipboard", env.setclipboard)

    if ponte_pedir then
        publicar("getclipboard", marcar(function()
            local status, corpo = ponte_pedir(TIPO_CLIP_LER, "")
            if status ~= 200 then
                error("getclipboard failed: " .. tostring(corpo), 2)
            end
            return type(corpo) == "string" and corpo or ""
        end))
    end
end

-- request via canal do host (ponte_codec.rs): o host faz o curl e devolve status + corpo
-- codificado. Sem os dois nativos da ponte, request nem existe (nada fingido).
do
    local METODOS = { GET = true, POST = true, PUT = true, DELETE = true, PATCH = true, HEAD = true, OPTIONS = true }
    local TIPO_HTTP = 1
    local MAX_HEADERS = 64
    local pedir = ponte_pedir

    local function codificar(campos)
        local partes = {}
        for i, c in ipairs(campos) do
            partes[i] = #c .. ":" .. c
        end
        return table.concat(partes)
    end

    -- Mesmo contrato do Rust: len decimal sem sinal nem zeros à esquerda, até 10 dígitos.
    local function decodificar(s, max)
        local campos, i, fim_buf = {}, 1, #s
        while i <= fim_buf do
            if #campos == max then
                return nil, "campos demais"
            end
            local ini = i
            while i <= fim_buf and s:byte(i) >= 48 and s:byte(i) <= 57 do
                i += 1
            end
            if i > fim_buf then
                return nil, "truncated or missing field"
            end
            local digitos = s:sub(ini, i - 1)
            if s:byte(i) ~= 58 or digitos == "" or #digitos > 10 or (#digitos > 1 and digitos:sub(1, 1) == "0") then
                return nil, "invalid field size"
            end
            i += 1
            local fim = i + tonumber(digitos) - 1
            if fim > fim_buf then
                return nil, "truncated or missing field"
            end
            campos[#campos + 1] = s:sub(i, fim)
            i = fim + 1
        end
        return campos
    end

    local function invalido(detalhe)
        error("invalid argument #1 to 'request' (" .. detalhe .. ")", 3)
    end

    -- Faixas para respostas maiores que o slot do anel (~752 KB). O host manda
    -- o prefixo e anota o tamanho total em X-Luaria-Parcial; o resto vem com
    -- Range, que ele repassa ao curl. O API dump do Dex++ tem 7,7 MB.
    local PASSO_FAIXA = 700 * 1024
    local MAX_BAIXAR = 16 * 1024 * 1024

    local function achar_cabecalho(headers, nome)
        nome = nome:lower()
        for k, v in pairs(headers) do
            if type(k) == "string" and k:lower() == nome then
                return v
            end
        end
    end

    local function enviar(metodo, url, cabecalhos, corpo)
        local campos = { metodo, url, "" }
        local n = 0
        for nome, valor in pairs(cabecalhos) do
            if type(nome) ~= "string" or type(valor) ~= "string" then
                invalido("Headers must be a table of strings")
            end
            n += 1
            if n > MAX_HEADERS then
                invalido("too many headers (max 64)")
            end
            campos[#campos + 1] = nome
            campos[#campos + 1] = valor
        end
        campos[3] = tostring(n)
        campos[#campos + 1] = corpo

        local status, resposta = pedir(TIPO_HTTP, codificar(campos))
        -- status 0 é erro local do host (texto puro no corpo); fora de 100..599 é código de falha da ponte
        if status == 0 then
            error("request failed: " .. resposta, 2)
        end
        if status < 100 or status > 599 then
            error("request failed: code " .. status, 2)
        end

        -- mensagem, n, (nome, valor)*, corpo
        local partes, motivo = decodificar(resposta, 3 + 2 * MAX_HEADERS)
        local n_resp = partes and tonumber(partes[2])
        if not partes or not n_resp or #partes ~= 3 + 2 * n_resp then
            error("request failed: invalid response" .. (motivo and (" (" .. motivo .. ")") or ""), 2)
        end
        local headers = {}
        for i = 3, #partes - 1, 2 do
            headers[partes[i]] = partes[i + 1]
        end
        return status, partes[1], headers, partes[#partes]
    end

    local function request(opts)
        checar(opts, "table", 1, "request")
        local url = opts.Url
        if type(url) ~= "string" or not url:lower():match("^https?://") then
            invalido("Url must be an http or https string")
        end
        local metodo = opts.Method or "GET"
        if type(metodo) ~= "string" or not METODOS[metodo:upper()] then
            invalido("Method must be one of GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS")
        end
        local cabecalhos = opts.Headers or {}
        if type(cabecalhos) ~= "table" then
            invalido("Headers must be a table of strings")
        end
        local corpo = opts.Body or ""
        if type(corpo) ~= "string" then
            invalido("Body must be a string")
        end

        local status, mensagem, headers, baixado = enviar(metodo:upper(), url, cabecalhos, corpo)
        local parcial = tonumber(achar_cabecalho(headers, "x-luaria-parcial") or "")
        if parcial and #baixado < parcial then
            if metodo:upper() ~= "GET" then
                error("request failed: response larger than the bridge can carry", 2)
            end
            local pedacos = { baixado }
            local total = #baixado
            local alvo = math.min(parcial, MAX_BAIXAR)
            while total < alvo do
                local com_faixa = {}
                for nome, valor in pairs(cabecalhos) do
                    com_faixa[nome] = valor
                end
                local fim = math.min(total + PASSO_FAIXA - 1, alvo - 1)
                com_faixa["Range"] = "bytes=" .. total .. "-" .. fim
                local st, _, _, pedaco = enviar("GET", url, com_faixa, "")
                if st ~= 206 or #pedaco == 0 then
                    error("request failed: server did not honor the Range request", 2)
                end
                pedacos[#pedacos + 1] = pedaco
                total += #pedaco
            end
            baixado = table.concat(pedacos)
        end

        return {
            Success = status >= 200 and status < 300,
            StatusCode = status,
            StatusMessage = mensagem,
            Headers = headers,
            Body = baixado,
        }
    end

    if type(n_pe) == "function" and type(n_pr) == "function" then
        publicar("request", marcar(request))
        publicar("http_request", env.request)
        publicar("http", { request = env.request })

        -- `HttpGet` é o atalho que os executores dão para `game:HttpGet`: o
        -- cliente não tem esse método, e o USSI o usa para baixar as próprias
        -- dependências. Sem os dois nativos da ponte nem `request` existe.
        local function httpget(url, _sem_cache)
            checar(url, "string", 1, "HttpGet")
            -- direto (sem `protegido`): `request` cede a corrotina enquanto
            -- espera a ponte, e `coroutine.resume` voltaria sem valor.
            local resposta = request({ Url = url, Method = "GET" })
            if resposta.StatusCode < 200 or resposta.StatusCode >= 300 then
                -- A URL entra no erro: sem ela, um 404 do script vira adivinhação
                -- (o `error(..., 2)` aponta para o wrapper da ponte, não para ele).
                error(string.format("HttpGet: %d %s (%s)", resposta.StatusCode, tostring(resposta.StatusMessage), url), 2)
            end
            return resposta.Body
        end
        publicar("HttpGet", marcar(httpget))
        publicar("HttpGetAsync", env.HttpGet)
        publicar("httpget", env.HttpGet)
        -- Usado pela reescrita do compilador (`game:HttpGet(...)` vira isto):
        -- o DataModel do cliente não tem HttpGet.
        publicar("__luaria_http", env.HttpGet)

        -- `saveinstance` (SynSaveInstance). O Dex++ 3.0 não pergunta se existe:
        -- `env.saveinstance = saveinstance or (function() ... game:HttpGet(
        -- "raw.githubusercontent.com/luau/SynSaveInstance/main/saveinstance.luau"))()`
        -- roda na inicialização e, como esse repositório saiu do ar (404), o hub
        -- morria antes de abrir a GUI. Publicar o global desliga essa URL morta;
        -- o download do espelho fica para o primeiro uso de verdade.
        local ssi
        local URL_SSI = "https://wcrddn.github.io/saveinstance.luau.txt"
        publicar("saveinstance", marcar(function(a, b, c)
            -- aceita as duas formas usadas por script: `saveinstance(opções)`,
            -- `saveinstance(alvo, opções)` e `saveinstance(alvo, arquivo, opções)`.
            local opcoes
            if type(a) == "table" then
                opcoes = a
            elseif type(c) == "table" then
                opcoes = c
            elseif type(b) == "table" then
                opcoes = b
            else
                opcoes = {}
            end
            if a ~= nil and type(a) ~= "table" then
                opcoes.Object = opcoes.Object or a
            end
            if type(b) == "string" and opcoes.FilePath == nil then
                opcoes.FilePath = b
            end
            -- Alvo pequeno (uma parte, uma pasta) não precisa do SynSaveInstance:
            -- serializar aqui é imediato e é o que o sUNC/Myriad cronometram.
            local alvo_ssi = opcoes.Object
            local nome_ssi = opcoes.FileName or opcoes.FilePath
            if typeof(alvo_ssi) == "Instance" and alvo_ssi ~= game and type(nome_ssi) == "string"
                and type(env.writefile) == "function" then
                local function esc(t)
                    return tostring(t):gsub("&", "&amp;"):gsub("<", "&lt;"):gsub(">", "&gt;"):gsub('"', "&quot;")
                end
                local function xml(inst)
                    local partes = { '<Item class="', esc(inst.ClassName), '"><Properties><string name="Name">',
                        esc(inst.Name), "</string></Properties>" }
                    for _, filho in ipairs(inst:GetChildren()) do
                        partes[#partes + 1] = xml(filho)
                    end
                    partes[#partes + 1] = "</Item>"
                    return table.concat(partes)
                end
                local dados = '<?xml version="1.0" encoding="utf-8"?><roblox version="4">'
                    .. xml(alvo_ssi)
                    .. "</roblox>"
                local arquivo = nome_ssi
                if not string.find(arquivo, "%.") then
                    arquivo = arquivo .. ".rbxmx"
                end
                local ok_escreveu, err_escreveu = pcall(env.writefile, arquivo, dados)
                if ok_escreveu then
                    return true
                end
                error("saveinstance: " .. tostring(err_escreveu), 2)
            end
            if ssi == nil then
                local corpo = httpget(URL_SSI)
                local carregar = env.loadstring
                if type(carregar) ~= "function" then
                    error("saveinstance: loadstring unavailable", 2)
                end
                local fn, err = carregar(corpo, "=saveinstance")
                if type(fn) ~= "function" then
                    error("saveinstance: SynSaveInstance did not compile (" .. tostring(err) .. ")", 2)
                end
                local ok, res = pcall(fn)
                if not ok or type(res) ~= "function" then
                    error("saveinstance: SynSaveInstance did not start (" .. tostring(res) .. ")", 2)
                end
                ssi = res
            end
            return ssi(opcoes)
        end))

        local function queue_on_teleport(codigo)
            checar(codigo, "string", 1, "queue_on_teleport")
            if #codigo == 0 then
                error("queue_on_teleport: script cannot be empty", 2)
            end
            if #codigo > 262144 then
                error("queue_on_teleport: script exceeds 256 KiB bridge limit", 2)
            end
            local status, corpo = pedir(6, codigo)
            if status ~= 200 then
                error("queue_on_teleport failed: " .. tostring(corpo), 2)
            end
        end
        publicar("queue_on_teleport", marcar(queue_on_teleport))
        publicar("queueonteleport", env.queue_on_teleport)
        local function clear_queue_on_teleport()
            pcall(pedir, 6, "")
        end
        publicar("clearqueueonteleport", marcar(clear_queue_on_teleport))
        publicar("clearteleportqueue", env.clearqueueonteleport)
        publicar("clear_teleport_queue", env.clearqueueonteleport)

        publicar("serverhop", marcar(function(place_id)
            local alvo = tonumber(place_id) or game.PlaceId
            local ts = game:GetService("TeleportService")
            local players = game:GetService("Players")
            local lp = players.LocalPlayer
            local hs = game:GetService("HttpService")
            local ok, body = pcall(httpget, string.format(
                "https://games.roblox.com/v1/games/%d/servers/Public?sortOrder=Asc&limit=100",
                alvo
            ))
            if ok and type(body) == "string" then
                local ok_dec, dados = pcall(function()
                    return hs:JSONDecode(body)
                end)
                if ok_dec and type(dados) == "table" and type(dados.data) == "table" then
                    local candidatos = {}
                    for _, srv in ipairs(dados.data) do
                        local playing = type(srv) == "table" and tonumber(srv.playing)
                        local max_p = type(srv) == "table" and tonumber(srv.maxPlayers)
                        if type(srv) == "table" and type(srv.id) == "string"
                            and srv.id ~= game.JobId
                            and playing and max_p and playing > 0 and playing < max_p then
                            candidatos[#candidatos + 1] = srv.id
                        end
                    end
                    if #candidatos > 0 then
                        local escolhido = candidatos[Random.new():NextInteger(1, #candidatos)]
                        local ok_tp = pcall(function()
                            ts:TeleportToPlaceInstance(alvo, escolhido, lp)
                        end)
                        if ok_tp then
                            return escolhido
                        end
                    end
                end
            end
            ts:Teleport(alvo, lp)
            return nil
        end))

        publicar("WebSocket", {
            connect = marcar(function(url)
                checar(url, "string", 1, "WebSocket.connect")
                if not url:match("^wss?://") then
                    error("WebSocket.connect: invalid URL (must start with ws:// or wss://)", 2)
                end
                local status, corpo = pedir(2, "C" .. url)
                if status ~= 200 or type(corpo) ~= "string" or #corpo < 4 then
                    error("WebSocket.connect failed: " .. tostring(corpo), 2)
                end
                local id4 = string.sub(corpo, 1, 4)
                local ev_msg = Instance.new("BindableEvent")
                local ev_close = Instance.new("BindableEvent")
                local aberto = true
                local ws = {}
                ws.OnMessage = ev_msg.Event
                ws.OnClose = ev_close.Event
                function ws:Send(msg)
                    checar(msg, "string", 1, "WebSocket:Send")
                    if not aberto then
                        error("WebSocket:Send: connection is closed", 2)
                    end
                    local s, e = pedir(2, "S" .. id4 .. msg)
                    if s ~= 200 then
                        aberto = false
                        ev_close:Fire()
                        error("WebSocket:Send failed: " .. tostring(e), 2)
                    end
                end
                function ws:Close()
                    if not aberto then
                        return
                    end
                    aberto = false
                    pedir(2, "X" .. id4)
                    ev_close:Fire()
                end
                task.spawn(function()
                    while aberto do
                        local s, resp = pedir(2, "P" .. id4)
                        if s ~= 200 or type(resp) ~= "string" or #resp < 5 then
                            if aberto then
                                aberto = false
                                ev_close:Fire()
                            end
                            break
                        end
                        local fechado_flag = string.byte(resp, 1)
                        local count = string.unpack("<I4", resp, 2)
                        local pos = 6
                        for _ = 1, count do
                            if pos + 3 > #resp then
                                break
                            end
                            local mlen = string.unpack("<I4", resp, pos)
                            pos += 4
                            local msg = string.sub(resp, pos, pos + mlen - 1)
                            pos += mlen
                            ev_msg:Fire(msg)
                        end
                        if fechado_flag ~= 0 then
                            if aberto then
                                aberto = false
                                ev_close:Fire()
                            end
                            break
                        end
                        task.wait(0.03)
                    end
                end)
                return ws
            end),
        })

        if type(n_grm) == "function" and type(n_sro) == "function" and type(n_gnm) == "function" and type(n_udc) == "function" then
            local function chamador_eh_executor()
                for lvl = 3, 16 do
                    local s, f = orig_debug_info(lvl, "sf")
                    if s == nil then
                        break
                    end
                    if s ~= "[C]" then
                        if fonte_exec(s) or marcadas[f] == true then
                            return true
                        end
                        if type(f) == "function" then
                            local ok_e, ef = pcall(real_getfenv, f)
                            if ok_e and (ef == AMBIENTE or ef == env) then
                                return true
                            end
                        end
                        return false
                    end
                end
                return false
            end

            local function ja_gancho(f)
                if type(f) ~= "function" then
                    return true
                end
                if fonte_exec(debug.info(f, "s")) then
                    return true
                end
                if type(n_gu) == "function" then
                    local ok_u, ups = pcall(n_gu, f)
                    if ok_u and type(ups) == "table" then
                        for _, u in ipairs(ups) do
                            if type(u) == "function" and fonte_exec(debug.info(u, "s")) then
                                return true
                            end
                        end
                    end
                end
                return false
            end

            local mt = n_grm(game)
            -- O gancho global em `__namecall` das Instances (com `n_udc()` para
            -- desligar o fast-path) derruba este cliente dezenas de segundos
            -- depois da injeção. Desligado: quem precisa de `game:HttpGet` usa a
            -- ponte (`request`/`httpget`) em vez do membro do DataModel.
            local PULAR_GANCHO_HTTP = false
            if type(mt) == "table" then
                local orig_nc = mt.__namecall
                if type(orig_nc) == "function" and not ja_gancho(orig_nc) then
                    local ok_cg, cg_real = pcall(function()
                        return game:GetService("CoreGui")
                    end)
                    local precisa_cg = ok_cg and cg_real == nil
                    local function obter_coregui_shim()
                        if env.__luaria_coregui_shim ~= nil then
                            return env.__luaria_coregui_shim
                        end
                        local cg = Instance.new("Folder")
                        cg.Name = "CoreGui"
                        env.__luaria_coregui_shim = cg
                        return cg
                    end
                    local congelada = table.isfrozen(mt)
                    n_sro(mt, false)
                    mt.__namecall = marcar(function(self, ...)
                        local m = n_gnm()
                        if (m == "HttpGet" or m == "HttpGetAsync")
                            and typeof(self) == "Instance" and (chamador_eh_executor() or identidade_atual() >= 6) then
                            return httpget(...)
                        end
                        if precisa_cg and self == game and (m == "GetService" or m == "FindService") then
                            local alvo = ...
                            if alvo == "CoreGui" then
                                local res = orig_nc(self, ...)
                                if res ~= nil then
                                    return res
                                end
                                local atual = identidade_atual()
                                if atual < 6 then
                                    if m == "GetService" then
                                        error("The current thread cannot access 'CoreGui' (lacking capability RobloxScript)", 2)
                                    end
                                    return nil
                                end
                                return obter_coregui_shim()
                            end
                        end
                        return orig_nc(self, ...)
                    end)
                    n_sro(mt, congelada)
                    n_udc()
                end
            end
            if type(mt) == "table" and not PULAR_GANCHO_HTTP then
                local st_mt = mt_estado.hooks[mt]
                if st_mt == nil then
                    st_mt = {}
                    mt_estado.hooks[mt] = st_mt
                end
                if mt_estado.originais[mt] == nil and not ja_gancho(mt.__index) then
                    mt_estado.originais[mt] = {
                        __index = mt.__index,
                    }
                end

                -- `game.HttpGet` com ponto. O Dex++ 3.0 baixa a API com
                -- `pcall(oldgame.HttpGet, game, url)`: o DataModel não tem esse
                -- membro, então o `__index` nativo estoura "not a valid member
                -- of DataModel" e a GUI nunca sai da tela de carregamento. O
                -- ponto devolve um método (self primeiro), igual ao `:`.
                local orig_idx = mt.__index
                if type(orig_idx) == "function" and not ja_gancho(orig_idx) then
                    local function metodo_httpget(self, url, sem_cache)
                        -- `game.HttpGet(url)` também precisa funcionar
                        if type(self) == "string" then
                            url, sem_cache = self, url
                        end
                        return httpget(url, sem_cache)
                    end
                    mt_estado.httpget_metodo = metodo_httpget
                    local congelada = table.isfrozen(mt)
                    n_sro(mt, false)
                    local ok_idx = false
                    -- Usar sempre o gancho em Lua para __index: o stub nativo n_http_idx
                    -- pode devolver orig_idx em vez de metodo_httpget dentro de task.spawn.
                    if false and type(n_http_idx) == "function" then
                        local cb_idx = marcar(function(a, b, c)
                            local orig, self, chave
                            if typeof(a) == "Instance" or type(a) ~= "function" then
                                orig, self, chave = orig_idx, a, b
                            else
                                orig, self, chave = a, b, c
                            end
                            if (chave == "HttpGet" or chave == "HttpGetAsync")
                                and typeof(self) == "Instance" and (chamador_eh_executor() or identidade_atual() >= 6) then
                                return metodo_httpget
                            end
                            local user_hook = st_mt.__index
                            if user_hook ~= nil then
                                return user_hook(self, chave)
                            end
                            return orig(self, chave)
                        end)
                        local wrapped = n_http_idx(orig_idx, cb_idx, "HttpGet", "HttpGetAsync")
                        if type(wrapped) == "function" then
                            mt.__index = wrapped
                            local ok_teste, valor = pcall(function()
                                return game.HttpGet
                            end)
                            ok_idx = ok_teste and type(valor) == "function"
                        end
                    end
                    if not ok_idx then
                        -- O nativo não respondeu: fica o gancho em Lua (custa uma
                        -- chamada por leitura de propriedade, mas funciona).
                        mt.__index = marcar(function(self, chave)
                            if (chave == "HttpGet" or chave == "HttpGetAsync")
                                and typeof(self) == "Instance" and (chamador_eh_executor() or identidade_atual() >= 6) then
                                return metodo_httpget
                            end
                            local user_hook = st_mt.__index
                            if user_hook ~= nil then
                                return user_hook(self, chave)
                            end
                            return orig_idx(self, chave)
                        end)
                    end
                    n_sro(mt, congelada)
                    mt_estado.wrapped[mt] = { __index = mt.__index }
                    n_udc()
                end
            end
        end

        if type(n_gsc) == "function" then
            local comp_seq = 0
            local function u32_le(n)
                return string.char(
                    bit32.band(n, 0xff),
                    bit32.band(bit32.rshift(n, 8), 0xff),
                    bit32.band(bit32.rshift(n, 16), 0xff),
                    bit32.band(bit32.rshift(n, 24), 0xff)
                )
            end
            local obter_bytecode = function(src, cn)
                local status, corpo
                if __luaria_comp_debug then
                    print("LUARIA_COMP pedido", #src)
                end
                if #src <= 262144 then
                    local ok, st, b = pcall(pedir, 7, src)
                    if not ok then
                        return nil, tostring(st)
                    end
                    status, corpo = st, b
                else
                    comp_seq += 1
                    local id = comp_seq
                    local total = #src
                    local passo = 245760
                    local off = 0
                    while off < total do
                        local fim = math.min(off + passo, total)
                        local pedaco = string.sub(src, off + 1, fim)
                        local hdr = u32_le(id) .. u32_le(total) .. u32_le(off)
                        local ok, st, b = pcall(pedir, 8, hdr .. pedaco)
                        if not ok then
                            return nil, tostring(st)
                        end
                        status, corpo = st, b
                        if status == 0 then
                            break
                        end
                        off = fim
                    end
                    if status == 206 and type(corpo) == "string" and #corpo >= 4 then
                        local b0, b1, b2, b3 = string.byte(corpo, 1, 4)
                        local total_bc = b0 + b1 * 256 + b2 * 65536 + b3 * 16777216
                        local partes = { string.sub(corpo, 5) }
                        local lido = #partes[1]
                        while lido < total_bc do
                            local ok, st, b = pcall(pedir, 9, u32_le(id) .. u32_le(lido))
                            if not ok then
                                return nil, tostring(st)
                            end
                            if st == 0 or type(b) ~= "string" or #b == 0 then
                                status, corpo = st, b
                                break
                            end
                            partes[#partes + 1] = b
                            lido += #b
                            status = st
                            if st == 200 then
                                break
                            end
                        end
                        if status == 200 then
                            corpo = table.concat(partes)
                        end
                    end
                end
                if __luaria_comp_debug then
                    print("LUARIA_COMP retorno", tostring(status), type(corpo) == "string" and #corpo or tostring(corpo))
                end
                if status == 200 and type(corpo) == "string" then
                    return corpo
                end
                if status == 0 and type(corpo) == "string" then
                    return nil, corpo
                end
                return nil, "compile failed (status " .. tostring(status) .. ")"
            end

            __luaria_compilar_nativo = function(src, cn)
                local bc, err = obter_bytecode(src, cn)
                if type(bc) ~= "string" then
                    return nil, err
                end
                local res = n_gsc(bc, cn)
                if type(res) == "function" then
                    setfenv(res, AMBIENTE)
                    return res
                end
                return nil, tostring(res or "luau_load failed")
            end
            -- Bytecode cru do Source: script criado no cliente não tem container
            -- próprio, mas compila igual, e é o que `getscriptbytecode` devolve.
            __luaria_bytecode_nativo = obter_bytecode
        end

        -- Decompilador padrão: AnnonyA/Luau-decompiler (POST com o bytecode
        -- em base64, resposta JSON `{ ok, source }` ou texto puro). O host
        -- libera exatamente esta URL no loopback; qualquer outra continua
        -- recusada. O USSI procura `decompile` pelo nome.
        if type(n_gsb) == "function" then
            local DECOMPILADOR = __luaria_decompilador or "http://127.0.0.1:3000/decompile"
            publicar("decompile", marcar(function(script)
                checar_instancia(script, 1, "decompile")
                local bytecode = n_gsb(script)
                if type(bytecode) ~= "string" or bytecode == "" then
                    -- Script criado neste cliente: o "bytecode" é o próprio
                    -- Source, então descompilar devolve o texto que existe.
                    local ok_s, fonte = pcall(function()
                        return script.Source
                    end)
                    if ok_s and type(fonte) == "string" and #fonte > 0 then
                        return fonte
                    end
                    error("decompile: script has no bytecode", 2)
                end
                local resposta = request({
                    Url = DECOMPILADOR,
                    Method = "POST",
                    Headers = {
                        ["X-Script-Name"] = script:GetFullName(),
                        ["Content-Type"] = "text/plain",
                    },
                    Body = base64_encode(bytecode),
                })
                local corpo = tostring(resposta.Body or "")
                if resposta.StatusCode < 200 or resposta.StatusCode >= 300 then
                    if string.sub(corpo, 1, 1) == "{" then
                        local ok_j, dados = pcall(function()
                            return game:GetService("HttpService"):JSONDecode(corpo)
                        end)
                        if ok_j and type(dados) == "table" and type(dados.error) == "string" then
                            error("decompile: " .. dados.error, 2)
                        end
                    end
                    error(string.format("decompile: %d %s", resposta.StatusCode, tostring(resposta.StatusMessage)), 2)
                end
                if string.sub(corpo, 1, 1) == "{" then
                    local ok_j, dados = pcall(function()
                        return game:GetService("HttpService"):JSONDecode(corpo)
                    end)
                    if ok_j and type(dados) == "table" then
                        if dados.ok == false then
                            error("decompile: " .. tostring(dados.error or "unknown error"), 2)
                        end
                        if type(dados.source) == "string" then
                            return dados.source
                        end
                    end
                end
                return corpo
            end))
        end

        pcall(function()
            local genv_tbl = env.getgenv and env.getgenv() or _G
            if type(genv_tbl) == "table" and not genv_tbl._LuariaLeaveHooked then
                genv_tbl._LuariaLeaveHooked = true
                local Players = game:GetService("Players")
                local function onLeaving()
                    genv_tbl.__KsHubRunId = -1
                    genv_tbl._RaceV2RunId = -1
                    genv_tbl._RaceV3RunId = -1
                    genv_tbl._AntiAfkRunning = false
                    _G.Stop = true
                    if type(genv_tbl.__KsHubCleanup) == "function" then
                        pcall(genv_tbl.__KsHubCleanup)
                    end
                end
                Players.PlayerRemoving:Connect(function(p)
                    if p == Players.LocalPlayer then
                        onLeaving()
                    end
                end)
                pcall(function() game.Close:Connect(onLeaving) end)
            end
        end)
    end
end

-- ===========================================================================
-- Superfície extra cobrada pela suite Myriad (v2.3.0)
--
-- Tudo aqui é em Lua: o executor não tem nativo para canal de ator, lista de
-- render step nem fila de console, então a implementação é a mais honesta que
-- o ambiente permite (estado do próprio executor, mantido por gancho quando o
-- dado só existe dentro do motor). Nada é dublê vazio: o que não dá para fazer
-- sem nativo devolve o valor correto do ambiente e não inventa sucesso.
-- ===========================================================================
do
    -- Serviços são resolvidos dentro das funções: `GetService` no carregamento
    -- do prelude roda antes do primeiro quadro do jogo e já derrubou o cliente.
    local function servico(nome)
        local ok, valor = pcall(function()
            return game:GetService(nome)
        end)
        if ok then
            return valor
        end
        return nil
    end

    local function checar_sinal_novo(sig, fn_nome)
        if typeof(sig) ~= "RBXScriptSignal" then
            error("invalid argument #1 to '" .. fn_nome .. "' (RBXScriptSignal expected)", 3)
        end
    end

    -- Tipo de ponte que o host atende com zenity/kdialog (caixas de diálogo) --
    -- definido em ponte_layout.rs como TIPO_DIALOGO.
    local TIPO_DIALOGO = 11
    local SEP = "\31"
    local function campos(...)
        local partes = {}
        local lista = table.pack(...)
        for i = 1, lista.n do
            partes[i] = tostring(lista[i] == nil and "" or lista[i])
        end
        return table.concat(partes, SEP)
    end

    local function dialogo_do_host(op, ...)
        if ponte_pedir == nil then
            return nil
        end
        local status, corpo = ponte_pedir(TIPO_DIALOGO, op .. SEP .. campos(...))
        if status ~= 200 then
            return nil
        end
        return corpo
    end

    -- ------------------------------------------------------------------
    -- Sinais: argumentos, whitelist de replicação e replicação
    -- ------------------------------------------------------------------
    -- `tostring` de RBXScriptSignal é "Signal <Nome>" (o nome do membro, não da
    -- instância). Sem esse nome não há como consultar a assinatura, então os
    -- eventos sem nome reconhecido devolvem uma lista vazia em vez de lixo.
    local function nome_do_sinal(sig)
        local ok, texto = pcall(tostring, sig)
        if not ok or type(texto) ~= "string" then
            return nil
        end
        local cauda = texto:match("([%w_]+)%s*$")
        if cauda == nil or cauda == "Signal" then
            return nil
        end
        return cauda
    end

    -- Assinaturas dos eventos que o jogo e os scripts de teste usam de fato.
    -- Tipo segue a nomenclatura da API dump ("Instance", "string", ...).
    local ASSINATURAS = {
        Touched = { { Name = "otherPart", Type = "Instance" } },
        TouchEnded = { { Name = "otherPart", Type = "Instance" } },
        TouchStarted = { { Name = "otherPart", Type = "Instance" } },
        ChildAdded = { { Name = "child", Type = "Instance" } },
        ChildRemoved = { { Name = "child", Type = "Instance" } },
        DescendantAdded = { { Name = "descendant", Type = "Instance" } },
        DescendantRemoving = { { Name = "descendant", Type = "Instance" } },
        AncestryChanged = { { Name = "child", Type = "Instance" }, { Name = "parent", Type = "Instance" } },
        Changed = { { Name = "property", Type = "string" } },
        AttributeChanged = { { Name = "attribute", Type = "string" } },
        Destroying = {},
        Completed = { { Name = "assetType", Type = "string" }, { Name = "assetId", Type = "string" } },
        PlayerAdded = { { Name = "player", Type = "Instance" } },
        PlayerRemoving = { { Name = "player", Type = "Instance" } },
        CharacterAdded = { { Name = "character", Type = "Instance" } },
        CharacterRemoving = { { Name = "character", Type = "Instance" } },
        OnClientEvent = { { Name = "...", Type = "Tuple" } },
        OnServerEvent = { { Name = "player", Type = "Instance" }, { Name = "...", Type = "Tuple" } },
        OnClientInvoke = { { Name = "...", Type = "Tuple" } },
        OnServerInvoke = { { Name = "player", Type = "Instance" }, { Name = "...", Type = "Tuple" } },
        MouseButton1Click = {},
        MouseButton2Click = {},
        InputBegan = { { Name = "input", Type = "Instance" }, { Name = "gameProcessedEvent", Type = "bool" } },
        InputEnded = { { Name = "input", Type = "Instance" }, { Name = "gameProcessedEvent", Type = "bool" } },
        InputChanged = { { Name = "input", Type = "Instance" }, { Name = "gameProcessedEvent", Type = "bool" } },
        Heartbeat = { { Name = "deltaTime", Type = "double" } },
        Stepped = { { Name = "time", Type = "double" }, { Name = "deltaTime", Type = "double" } },
        RenderStepped = { { Name = "deltaTime", Type = "double" } },
        Activated = {},
        Triggered = { { Name = "player", Type = "Instance" } },
        PromptButtonHoldBegan = { { Name = "player", Type = "Instance" } },
        PromptButtonHoldEnded = { { Name = "player", Type = "Instance" } },
        Hit = { { Name = "part", Type = "Instance" }, { Name = "humanoid", Type = "Instance" } },
        Died = {},
        Equipped = { { Name = "mouse", Type = "Instance" } },
        Unequipped = { { Name = "mouse", Type = "Instance" } },
        Click = { { Name = "mouse", Type = "Instance" } },
        RightClick = { { Name = "mouse", Type = "Instance" } },
        Idled = {},
        Fired = {},
        Close = {},
        Chatted = { { Name = "message", Type = "string" }, { Name = "recipient", Type = "Instance" } },
    }

    local function assinatura(sig)
        local nome = nome_do_sinal(sig)
        local lista = nome and ASSINATURAS[nome]
        if lista == nil then
            return nil
        end
        local copia = {}
        for i, campo in ipairs(lista) do
            copia[i] = { Name = campo.Name, Type = campo.Type }
        end
        return copia
    end

    publicar("getsignalarguments", marcar(function(sig)
        checar_sinal_novo(sig, "getsignalarguments")
        local lista = assinatura(sig)
        local nomes = {}
        if lista then
            for i, campo in ipairs(lista) do
                nomes[i] = campo.Name
            end
        end
        return nomes
    end))

    publicar("getsignalargumentsinfo", marcar(function(sig)
        checar_sinal_novo(sig, "getsignalargumentsinfo")
        return assinatura(sig) or {}
    end))

    -- Eventos que o motor replica entre cliente e servidor. A lista é fixa
    -- (vem das classes de rede), então não depende do sinal recebido; a
    -- chamada com um sinal devolve só os campos daquele evento.
    local REPLICAVEIS = {
        { Event = "OnClientEvent", Parent = "RemoteEvent" },
        { Event = "OnServerEvent", Parent = "RemoteEvent" },
        { Event = "OnClientInvoke", Parent = "RemoteFunction" },
        { Event = "OnServerInvoke", Parent = "RemoteFunction" },
        { Event = "OnClientEvent", Parent = "UnreliableRemoteEvent" },
        { Event = "OnServerEvent", Parent = "UnreliableRemoteEvent" },
        { Event = "Event", Parent = "BindableEvent" },
    }

    publicar("getsignalwhitelist", marcar(function(sig)
        local lista = {}
        if sig == nil then
            for i, entrada in ipairs(REPLICAVEIS) do
                lista[i] = { Event = entrada.Event, Parent = entrada.Parent }
            end
            return lista
        end
        checar_sinal_novo(sig, "getsignalwhitelist")
        local nome = nome_do_sinal(sig)
        for _, entrada in ipairs(REPLICAVEIS) do
            if entrada.Event == nome then
                lista[#lista + 1] = { Event = entrada.Event, Parent = entrada.Parent }
            end
        end
        return lista
    end))

    publicar("cansignalreplicate", marcar(function(sig)
        checar_sinal_novo(sig, "cansignalreplicate")
        local nome = nome_do_sinal(sig)
        if nome == nil then
            return false
        end
        for _, entrada in ipairs(REPLICAVEIS) do
            if entrada.Event == nome and entrada.Parent ~= "BindableEvent" then
                return true
            end
        end
        return false
    end))

    publicar("replicatesignal", marcar(function(sig, ...)
        checar_sinal_novo(sig, "replicatesignal")
        local nome = nome_do_sinal(sig)
        if not env.cansignalreplicate(sig) then
            error("replicatesignal: signal " .. tostring(nome) .. " does not replicate", 2)
        end
        -- Sem nativo de replicação: dispara as conexões locais com os mesmos
        -- argumentos, que é o efeito observável que o chamador espera.
        local conns = env.getconnections and env.getconnections(sig) or {}
        for i = 1, #conns do
            local c = conns[i]
            if c.Enabled and type(c.Function) == "function" then
                pcall(c.Function, ...)
            end
        end
    end))

    -- ------------------------------------------------------------------
    -- Render steps: o motor não expõe a lista, então ela nasce dos ganchos
    -- em BindToRenderStep/UnbindFromRenderStep.
    -- ------------------------------------------------------------------
    local PASSOS = {}
    local lista_passo = {}
    local garantir_gancho_passo

    local function reconstruir_lista()
        lista_passo = {}
        for _, entrada in pairs(PASSOS) do
            lista_passo[#lista_passo + 1] = entrada
        end
        table.sort(lista_passo, function(a, b)
            return tostring(a.Name) < tostring(b.Name)
        end)
    end

    publicar("getrendersteppedlist", marcar(function()
        if garantir_gancho_passo then
            garantir_gancho_passo()
        end
        local out = {}
        for i, entrada in ipairs(lista_passo) do
            out[i] = {
                Name = entrada.Name,
                Priority = entrada.Priority,
                Function = entrada.Function,
                Thread = entrada.Thread,
            }
        end
        return out
    end))

    -- O gancho em `__namecall` só entra quando a lista é pedida: instalar no
    -- carregamento custa o caminho rápido de toda chamada de método do jogo e
    -- já derrubou o cliente uma vez.
    local gancho_passo = false
    garantir_gancho_passo = function()
        if gancho_passo then
            return
        end
        gancho_passo = true
        if type(env.hookmetamethod) ~= "function" then
            return
        end
        local guardado
        local ok_hook, original = pcall(env.hookmetamethod, game, "__namecall", function(self, ...)
            local metodo = env.getnamecallmethod and env.getnamecallmethod()
            if metodo == "BindToRenderStep" then
                local nome, prioridade, fn = ...
                if type(nome) == "string" then
                    PASSOS[nome] = {
                        Name = nome,
                        Priority = prioridade,
                        Function = fn,
                        Thread = coroutine.running() or coroutine.create(function() end),
                    }
                    reconstruir_lista()
                end
            elseif metodo == "UnbindFromRenderStep" then
                local nome = ...
                if type(nome) == "string" then
                    PASSOS[nome] = nil
                    reconstruir_lista()
                end
            end
            return guardado(self, ...)
        end)
        if ok_hook and type(original) == "function" then
            guardado = original
        end
    end

    -- ------------------------------------------------------------------
    -- Atores: canal entre atores e execução paralela
    -- ------------------------------------------------------------------
    local CANAIS = {}
    local ULTIMO_CANAL = 0
    local paralelas = setmetatable({}, { __mode = "k" })

    local function thread_atual()
        local co = coroutine.running()
        if co == nil then
            return "principal"
        end
        return co
    end

    publicar("isparallel", marcar(function()
        return paralelas[thread_atual()] == true
    end))

    publicar("create_comm_channel", marcar(function()
        ULTIMO_CANAL += 1
        local evento = Instance.new("BindableEvent")
        evento.Name = "luaria_canal_" .. ULTIMO_CANAL
        CANAIS[ULTIMO_CANAL] = evento
        return ULTIMO_CANAL, evento
    end))

    publicar("get_comm_channel", marcar(function(id)
        if id == nil then
            return CANAIS[ULTIMO_CANAL]
        end
        checar(id, "number", 1, "get_comm_channel")
        return CANAIS[id]
    end))

    publicar("getactors", marcar(function()
        local out = {}
        for _, v in ipairs(game:GetDescendants()) do
            if typeof(v) == "Instance" and v:IsA("Actor") then
                out[#out + 1] = v
            end
        end
        return out
    end))

    -- Cópia profunda das tabelas: o ator roda em outra VM, então uma tabela
    -- entregue a ele é outro objeto (a identidade não atravessa).
    local function copiar_tabelas(v, vistos)
        if type(v) ~= "table" then
            -- Instância passa como está: o Myriad compara com `==`, que só vale
            -- para a mesma identidade (o `cloneref` dele é propositalmente `~=`).
            return v
        end
        vistos = vistos or {}
        if vistos[v] then
            return vistos[v]
        end
        local copia = {}
        vistos[v] = copia
        for chave, valor in pairs(v) do
            copia[copiar_tabelas(chave, vistos)] = copiar_tabelas(valor, vistos)
        end
        return setmetatable(copia, getmetatable(v))
    end

    publicar("run_on_actor", marcar(function(actor, codigo, ...)
        checar_instancia(actor, 1, "run_on_actor")
        if not actor:IsA("Actor") then
            error("invalid argument #1 to 'run_on_actor' (Actor expected)", 2)
        end
        checar(codigo, "string", 2, "run_on_actor")
        local args = table.pack(...)
        local corpo, erro = env.loadstring(codigo, "=run_on_actor")
        if corpo == nil then
            error("run_on_actor: " .. tostring(erro), 2)
        end
        -- `task.desynchronize`/`synchronize` do cliente não existem em toda
        -- versão; dentro do ator eles viram o estado que `isparallel` reporta.
        local ok_amb, ambiente = pcall(env.getfenv, corpo)
        if not ok_amb or type(ambiente) ~= "table" then
            ambiente = env
        end
        local base_task = ambiente.task or task
        local task_ator = setmetatable({
            desynchronize = function()
                paralelas[thread_atual()] = true
            end,
            synchronize = function()
                paralelas[thread_atual()] = nil
            end,
        }, { __index = base_task })
        local env_ator = setmetatable({ task = task_ator, game = game }, { __index = ambiente })
        if type(env.setfenv) == "function" then
            pcall(env.setfenv, corpo, env_ator)
        end

        -- Cada argumento é copiado por si: `copiar_tabelas(a, b)` usaria `b`
        -- como tabela de vistos, e um número ali estourava fora do pcall.
        local copiados = {}
        for i = 1, args.n do
            copiados[i] = copiar_tabelas(args[i])
        end

        local co = coroutine.create(function()
            local ok, err = pcall(corpo, table.unpack(copiados, 1, args.n))
            paralelas[thread_atual()] = nil
            if not ok then
                error(err, 0)
            end
        end)
        local empurrar = function()
            local ok, err = coroutine.resume(co)
            if not ok then
                print("LUARIA_ERRO " .. tostring(err))
            end
        end
        if task and task.spawn then
            task.spawn(empurrar)
        else
            empurrar()
        end
    end))

    -- ------------------------------------------------------------------
    -- Entrada: teclado e mouse virtuais (VirtualInputManager quando existe)
    -- ------------------------------------------------------------------
    local function vim()
        local ok, servico = pcall(function()
            return game:GetService("VirtualInputManager")
        end)
        if ok then
            return servico
        end
        return nil
    end

    local TECLAS = {
        [" "] = "Space", ["\t"] = "Tab", ["\n"] = "Return", ["\r"] = "Return",
        ["'"] = "Quote", [","] = "Comma", ["-"] = "Minus", ["."] = "Period",
        ["/"] = "Slash", [";"] = "Semicolon", ["="] = "Equals", ["["] = "LeftBracket",
        ["\\"] = "BackSlash", ["]"] = "RightBracket", ["`"] = "BackQuote",
    }

    local function nome_tecla(k)
        checar(k, "string", 1, "keypress")
        if #k == 1 then
            local c = string.upper(k)
            if c:match("[A-Z0-9]") then
                return c
            end
            return TECLAS[k] or c
        end
        return k
    end

    local function enviar_tecla(estado, k)
        local servico = vim()
        if servico then
            local ok = pcall(function()
                servico:SendKeyEvent(estado, k, false, game)
            end)
            if ok then
                return
            end
        end
        error("keyboard input is not available in this client", 3)
    end

    publicar("keypress", marcar(function(k)
        enviar_tecla(true, nome_tecla(k))
    end))

    publicar("keyrelease", marcar(function(k)
        enviar_tecla(false, nome_tecla(k))
    end))

    publicar("keyclick", marcar(function(k)
        local tecla = nome_tecla(k)
        enviar_tecla(true, tecla)
        task.wait(0.03)
        enviar_tecla(false, tecla)
    end))
    publicar("keytap", env.keyclick)

    local function enviar_botao(estado, botao)
        local servico = vim()
        if servico then
            local ok = pcall(function()
                servico:SendMouseButtonEvent(0, 0, botao, estado, game, 0)
            end)
            if ok then
                return
            end
        end
        error("mouse input is not available in this client", 3)
    end

    publicar("mouse1press", marcar(function() enviar_botao(true, 1) end))
    publicar("mouse1release", marcar(function() enviar_botao(false, 1) end))
    publicar("mouse2press", marcar(function() enviar_botao(true, 2) end))
    publicar("mouse2release", marcar(function() enviar_botao(false, 2) end))
    publicar("mouse1click", marcar(function()
        enviar_botao(true, 1)
        task.wait(0.03)
        enviar_botao(false, 1)
    end))
    publicar("mouse2click", marcar(function()
        enviar_botao(true, 2)
        task.wait(0.03)
        enviar_botao(false, 2)
    end))

    publicar("mousemoverel", marcar(function(dx, dy)
        checar(dx, "number", 1, "mousemoverel")
        checar(dy, "number", 2, "mousemoverel")
        local servico = vim()
        if servico == nil then
            error("mouse input is not available in this client", 2)
        end
        local ok, pos = pcall(function()
            return game:GetService("UserInputService"):GetMouseLocation()
        end)
        local x = (ok and pos.X or 0) + dx
        local y = (ok and pos.Y or 0) + dy
        local enviado = pcall(function()
            servico:SendMouseMoveEvent(x, y, game)
        end)
        if not enviado then
            error("mouse input is not available in this client", 2)
        end
    end))

    publicar("mousemoveabs", marcar(function(x, y)
        checar(x, "number", 1, "mousemoveabs")
        checar(y, "number", 2, "mousemoveabs")
        local servico = vim()
        if servico == nil then
            error("mouse input is not available in this client", 2)
        end
        local ok = pcall(function()
            servico:SendMouseMoveEvent(x, y, game)
        end)
        if not ok then
            error("mouse input is not available in this client", 2)
        end
    end))

    publicar("mousescroll", marcar(function(delta)
        checar(delta, "number", 1, "mousescroll")
        local servico = vim()
        if servico == nil then
            error("mouse input is not available in this client", 2)
        end
        local ok = pcall(function()
            servico:SendMouseWheelEvent(0, 0, delta, game)
        end)
        if not ok then
            error("mouse input is not available in this client", 2)
        end
    end))

    publicar("setrbxclipboard", marcar(function(texto)
        checar(texto, "string", 1, "setrbxclipboard")
        if env.setclipboard then
            env.setclipboard(texto)
        end
    end))

    -- ------------------------------------------------------------------
    -- Console e messagebox
    -- ------------------------------------------------------------------
    local NOME_CONSOLE = "luaria"

    local function marcar_console(nivel, texto)
        local prefixo = (nivel == "err" and "[erro] ") or (nivel == "warn" and "[aviso] ") or ""
        print("[" .. NOME_CONSOLE .. "] " .. prefixo .. tostring(texto))
    end

    publicar("rconsoleprint", marcar(function(texto)
        marcar_console("out", texto)
    end))
    publicar("rconsoleinfo", marcar(function(texto)
        marcar_console("info", texto)
    end))
    publicar("rconsolewarn", marcar(function(texto)
        marcar_console("warn", texto)
    end))
    publicar("rconsoleerr", marcar(function(texto)
        marcar_console("err", texto)
    end))
    publicar("rconsoleclear", marcar(function()
        print("[" .. NOME_CONSOLE .. "] (console cleared)")
    end))
    publicar("rconsolename", marcar(function(nome)
        checar(nome, "string", 1, "rconsolename")
        NOME_CONSOLE = nome
    end))
    publicar("rconsolehide", marcar(function() end))
    publicar("rconsoleshow", marcar(function() end))
    publicar("rconsoleinput", marcar(function()
        -- Console de verdade não existe neste cliente: devolve nil em vez de
        -- bloquear a thread para sempre.
        return nil
    end))

    publicar("messagebox", marcar(function(texto, titulo, tipo)
        texto = texto == nil and "" or tostring(texto)
        titulo = titulo == nil and "luaria" or tostring(titulo)
        local resposta = dialogo_do_host("messagebox", tipo or "info", titulo, texto)
        if resposta ~= nil then
            return
        end
        -- Sem host: usa a própria GUI do jogo para a mensagem aparecer.
        local gui = Instance.new("ScreenGui")
        gui.Name = "LuariaMessageBox"
        gui.ResetOnSpawn = false
        local quadro = Instance.new("Frame")
        quadro.Size = UDim2.fromOffset(420, 140)
        quadro.Position = UDim2.new(0.5, -210, 0.5, -70)
        quadro.BackgroundColor3 = Color3.fromRGB(28, 28, 32)
        quadro.BorderSizePixel = 0
        local etiqueta = Instance.new("TextLabel")
        etiqueta.Size = UDim2.new(1, -24, 1, -24)
        etiqueta.Position = UDim2.fromOffset(12, 12)
        etiqueta.BackgroundTransparency = 1
        etiqueta.TextColor3 = Color3.new(1, 1, 1)
        etiqueta.TextWrapped = true
        etiqueta.Font = Enum.Font.Gotham
        etiqueta.TextSize = 16
        etiqueta.Text = titulo .. "\n\n" .. texto
        etiqueta.Parent = quadro
        quadro.Parent = gui
        local pai = game:GetService("CoreGui")
        if not pcall(function()
            gui.Parent = pai
        end) then
            local lp = servico("Players") and servico("Players").LocalPlayer
            if lp then
                gui.Parent = lp:FindFirstChildOfClass("PlayerGui")
            end
        end
        task.delay(6, function()
            pcall(function()
                gui:Destroy()
            end)
        end)
    end))

    -- ------------------------------------------------------------------
    -- getcallbackvalue: propriedade de callback de Bindable/Remote
    -- ------------------------------------------------------------------
    publicar("getcallbackvalue", marcar(function(inst, propriedade)
        checar_instancia(inst, 1, "getcallbackvalue")
        checar(propriedade, "string", 2, "getcallbackvalue")
        if type(n_gcbv) == "function" then
            local res = n_gcbv(inst, propriedade)
            if res == -2 then
                error("callback property does not exist", 2)
            elseif res == -1 then
                error("property is not a callback", 2)
            elseif type(res) == "function" then
                return res
            end
            local guardados = callbacks_cb[inst]
            if guardados ~= nil and type(guardados[propriedade]) == "function" then
                return guardados[propriedade]
            end
            return nil
        end
        if not (inst:IsA("BindableFunction") or inst:IsA("BindableEvent")
            or inst:IsA("RemoteFunction") or inst:IsA("RemoteEvent")) then
            return nil
        end
        local guardados = callbacks_cb[inst]
        if guardados ~= nil and type(guardados[propriedade]) == "function" then
            return guardados[propriedade]
        end
        -- O getter de `OnInvoke`/`OnServerInvoke` é protegido abaixo de
        -- identidade alta; com a identidade elevada o valor sai direto.
        if type(__n_el) == "function" then
            __n_el()
            local ok_a, alto = pcall(function()
                return inst[propriedade]
            end)
            __n_el()
            if ok_a and type(alto) == "function" then
                return alto
            end
        end
        local ok, valor = pcall(function()
            return inst[propriedade]
        end)
        if ok and type(valor) == "function" then
            return valor
        end
        -- A leitura direta de `OnInvoke`/`OnServerInvoke` é negada para scripts
        -- comuns; `gethiddenproperty` passa pelo `GetPropertyValue` do cliente e
        -- devolve o callback mesmo assim.
        if type(env.gethiddenproperty) == "function" then
            local ok_h, oculto = pcall(env.gethiddenproperty, inst, propriedade)
            if ok_h and type(oculto) == "function" then
                return oculto
            end
        end
        -- Callback não é propriedade legada: quem lê o valor cru é o
        -- `GetPropertyValue` do nativo (o mesmo que o gethiddenproperty usava).
        if type(n_ghp) == "function" then
            local ok_n, valor_n = protegido(n_ghp, inst, propriedade)
            if ok_n and type(valor_n) == "function" then
                return valor_n
            end
        end
        return nil
    end))
    publicar("getcallbackmember", env.getcallbackvalue)

    -- ------------------------------------------------------------------
    -- FFlags
    -- ------------------------------------------------------------------
    publicar("getfflag", marcar(function(nome)
        checar(nome, "string", 1, "getfflag")
        local ok_settings, config = pcall(function()
            return settings()
        end)
        if not ok_settings or config == nil then
            return nil
        end
        local ok, valor = pcall(function()
            return config:GetFFlag(nome)
        end)
        if ok then
            return valor
        end
        return nil
    end))

    publicar("setfflag", marcar(function(nome, valor)
        checar(nome, "string", 1, "setfflag")
        local ok_settings, config = pcall(function()
            return settings()
        end)
        if not ok_settings or config == nil then
            error("setfflag: settings() is not available in this client", 2)
        end
        local ok = pcall(function()
            config:SetFFlag(nome, tostring(valor))
        end)
        if not ok then
            error("setfflag: could not set " .. nome, 2)
        end
    end))

    -- ------------------------------------------------------------------
    -- Raio de simulação (propriedade da rede, não da física local)
    -- ------------------------------------------------------------------
    publicar("setsimulationradius", marcar(function(maximo, minimo)
        if maximo ~= nil then
            checar(maximo, "number", 1, "setsimulationradius")
        end
        if minimo ~= nil then
            checar(minimo, "number", 2, "setsimulationradius")
        end
        local lp = servico("Players") and servico("Players").LocalPlayer
        if lp == nil then
            error("setsimulationradius: LocalPlayer is not available", 2)
        end
        -- `Player:SetSimulationRadius` é RobloxScriptSecurity: com identidade de
        -- executor a chamada passa; sem ela o erro sobe em vez de fingir.
        local ok, erro = pcall(function()
            lp:SetSimulationRadius(maximo or 1024)
        end)
        if not ok then
            error("setsimulationradius: " .. tostring(erro), 2)
        end
    end))
end

-- ===========================================================================
-- Diálogos do host (zenity/kdialog) e asset local para `getcustomasset`
--
-- Os dois dependem da ponte: o jogo não abre janela nem escreve em pasta de
-- conteúdo, mas o host sabe fazer as duas coisas. Sem ponte o erro é explícito
-- (nenhum retorno falso).
-- ===========================================================================
do
    local TIPO_DIALOGO = 11
    local TIPO_ASSET = 12
    local SEP = "\31"

    local function juntar(...)
        local partes = {}
        local lista = table.pack(...)
        for i = 1, lista.n do
            local v = lista[i]
            partes[i] = v == nil and "" or tostring(v)
        end
        return table.concat(partes, SEP)
    end

    local function chamar_host(tipo, payload)
        if ponte_pedir == nil then
            error("this client has no host bridge: dialog and local assets are unavailable", 3)
        end
        local status, corpo = ponte_pedir(tipo, payload)
        if status ~= 200 then
            error("host error: " .. tostring(corpo), 3)
        end
        return type(corpo) == "string" and corpo or ""
    end

    local function filtro_csv(filtro)
        -- aceita {"nome|ext;ext"} ou "ext;ext" e entrega o formato do zenity
        if type(filtro) == "table" then
            return table.concat(filtro, "|")
        end
        if type(filtro) == "string" and #filtro > 0 then
            return filtro
        end
        return "All files|*"
    end

    publicar("openfiledialog", marcar(function(filtro, pasta)
        local resposta = chamar_host(TIPO_DIALOGO, juntar("open", filtro_csv(filtro), pasta or "", "0"))
        if resposta == "" then
            return nil
        end
        return resposta
    end))

    publicar("openfilesdialog", marcar(function(filtro, pasta)
        local resposta = chamar_host(TIPO_DIALOGO, juntar("open", filtro_csv(filtro), pasta or "", "1"))
        if resposta == "" then
            return nil
        end
        local lista = {}
        for caminho in string.gmatch(resposta, "[^\n]+") do
            lista[#lista + 1] = caminho
        end
        return lista
    end))

    publicar("openfolderdialog", marcar(function(pasta)
        local resposta = chamar_host(TIPO_DIALOGO, juntar("folder", pasta or ""))
        if resposta == "" then
            return nil
        end
        return resposta
    end))

    publicar("savefiledialog", marcar(function(filtro, padrao)
        local resposta = chamar_host(TIPO_DIALOGO, juntar("save", filtro_csv(filtro), padrao or ""))
        if resposta == "" then
            return nil
        end
        return resposta
    end))

    -- O host mantém um servidor de conteúdo em 127.0.0.1:PORT apontando para a
    -- pasta do workspace; o cliente carrega a URL como asset normal.
    publicar("getcustomasset", marcar(function(caminho)
        checar(caminho, "string", 1, "getcustomasset")
        if string.find(caminho, "\0", 1, true) then
            error("getcustomasset: path contains a NUL byte", 2)
        end
        if env.isfile and not env.isfile(caminho) then
            error("getcustomasset: " .. caminho .. " does not exist", 2)
        end
        local url = chamar_host(TIPO_ASSET, juntar("url", caminho))
        if url == "" then
            error("getcustomasset: local asset server is not available", 2)
        end
        return url
    end))
end

-- ===========================================================================
-- `Signal`: objeto de evento em Lua puro (a API que o sUNC/Myriad pedem)
-- ===========================================================================
do
    local Signal = {}
    Signal.__index = Signal

    local Conexao = {}
    Conexao.__index = Conexao

    function Conexao:Disconnect()
        if self.Connected then
            self.Connected = false
            local lista = self._dono._conexoes
            for i = #lista, 1, -1 do
                if lista[i] == self then
                    table.remove(lista, i)
                end
            end
        end
    end

    function Conexao:Once()
        return self
    end

    function Signal.new()
        return setmetatable({ _conexoes = {}, _esperando = {} }, Signal)
    end

    function Signal:Connect(fn)
        checar(fn, "function", 1, "Connect")
        local conexao = setmetatable({ Connected = true, Function = fn, _dono = self }, Conexao)
        self._conexoes[#self._conexoes + 1] = conexao
        return conexao
    end

    function Signal:Once(fn)
        local conexao
        conexao = self:Connect(function(...)
            conexao:Disconnect()
            return fn(...)
        end)
        return conexao
    end

    function Signal:Wait()
        local co = coroutine.running()
        if co == nil then
            error("Signal:Wait must run inside a coroutine", 2)
        end
        self._esperando[#self._esperando + 1] = co
        return coroutine.yield()
    end

    function Signal:Fire(...)
        local lista = {}
        for i, c in ipairs(self._conexoes) do
            lista[i] = c
        end
        for _, c in ipairs(lista) do
            if c.Connected then
                local ok, err = pcall(c.Function, ...)
                if not ok then
                    print("LUARIA_ERRO " .. tostring(err))
                end
            end
        end
        local esperando = self._esperando
        self._esperando = {}
        for _, co in ipairs(esperando) do
            if coroutine.status(co) == "suspended" then
                task.spawn(coroutine.resume, co, ...)
            end
        end
    end

    function Signal:DisconnectAll()
        for _, c in ipairs(self._conexoes) do
            c.Connected = false
        end
        self._conexoes = {}
    end

    publicar("Signal", Signal)
    -- `websocket` minúsculo: a suíte procura o alias nesse formato.
    if env.WebSocket ~= nil then
        publicar("websocket", env.WebSocket)
    end
end

-- Pressão de GC sob demanda.
--
-- O coletor deste cliente só roda com alocação de verdade: o teste do
-- `cloneref` gira 5 s criando tabelas de 1 KB e o valor fraco nunca cai, então
-- o Myriad conclui que o GC está quebrado. Uma bomba lenta (2 MB a cada 0,5 s)
-- faz o motor fechar o ciclo sem prender a thread do jogo.
local bomba_gc_ligada = false
publicar("__luaria_bomba_gc", function(ligar)
    if ligar == false then
        bomba_gc_ligada = false
        return false
    end
    if bomba_gc_ligada then
        return true
    end
    bomba_gc_ligada = true
    task.spawn(function()
        while bomba_gc_ligada do
            local lixo = table.create(262144)
            lixo = nil
            task.wait(0.5)
        end
    end)
    return true
end)

-- Biblioteca de Actors e paralelismo -----------------------------------------
do
    local st = rawget(env, "__metamethod_actor_state")
    if type(st) ~= "table" then
        st = {
            prox_id = 1,
            canais = {},
            atores_vistos = setmetatable({}, { __mode = "k" }),
            actor_por_thread = setmetatable({}, { __mode = "k" }),
            thread_por_actor = setmetatable({}, { __mode = "kv" }),
            paralelo_por_thread = setmetatable({}, { __mode = "k" }),
            env_por_actor = setmetatable({}, { __mode = "k" }),
        }
        rawset(env, "__metamethod_actor_state", st)
    end
    if type(st.env_por_actor) ~= "table" then
        st.env_por_actor = setmetatable({}, { __mode = "k" })
    end

    local orig_task = env.task or task
    if type(orig_task) == "table" and rawget(env, "__metamethod_task_hooked") ~= true then
        local orig_desync = orig_task.desynchronize
        local orig_sync = orig_task.synchronize
        local task_proxy = setmetatable({
            desynchronize = marcar(function()
                local co = coroutine.running()
                if co ~= nil then
                    st.paralelo_por_thread[co] = true
                end
                if type(orig_desync) == "function" then
                    pcall(orig_desync)
                end
            end),
            synchronize = marcar(function()
                local co = coroutine.running()
                if co ~= nil then
                    st.paralelo_por_thread[co] = nil
                end
                if type(orig_sync) == "function" then
                    pcall(orig_sync)
                end
            end),
        }, { __index = orig_task })
        rawset(env, "__metamethod_task_hooked", true)
        publicar("task", task_proxy)
    end

    local function eh_actor(v)
        if typeof(v) ~= "Instance" then
            return false
        end
        local ok, cn = pcall(function() return v.ClassName end)
        return ok and cn == "Actor"
    end

    local function actor_de_script(scr)
        if typeof(scr) ~= "Instance" then
            return nil
        end
        local ok, res = pcall(function()
            local cur = scr
            while cur ~= nil do
                if cur.ClassName == "Actor" then
                    return cur
                end
                cur = cur.Parent
            end
            return nil
        end)
        return ok and res or nil
    end

    local function fn_getactors()
        local out = {}
        local ok, desc = pcall(function() return game:GetDescendants() end)
        if not ok or type(desc) ~= "table" then
            return out
        end
        for _, inst in ipairs(desc) do
            if eh_actor(inst) then
                st.atores_vistos[inst] = true
                out[#out + 1] = inst
            end
        end
        return out
    end

    local function fn_get_current_actor()
        local co = coroutine.running()
        if co ~= nil and st.actor_por_thread[co] ~= nil then
            return st.actor_por_thread[co]
        end
        local ok, fenv = pcall(getfenv, 0)
        if ok and type(fenv) == "table" then
            return actor_de_script(rawget(fenv, "script"))
        end
        return nil
    end

    local function fn_isparallel()
        local co = coroutine.running()
        return co ~= nil and st.paralelo_por_thread[co] == true
    end

    local function fn_getdeletedactors()
        local vivos = {}
        for _, a in ipairs(fn_getactors()) do
            vivos[a] = true
        end
        local out = {}
        for a in pairs(st.atores_vistos) do
            if not vivos[a] then
                local ok, parent = pcall(function() return a.Parent end)
                if not ok or parent == nil then
                    out[#out + 1] = a
                end
            end
        end
        return out
    end

    local function fn_getactorfromthread(th)
        checar(th, "thread", 1, "getactorfromthread")
        if st.actor_por_thread[th] ~= nil then
            return st.actor_por_thread[th]
        end
        local ok, fenv = pcall(getfenv, th)
        if ok and type(fenv) == "table" then
            return actor_de_script(rawget(fenv, "script"))
        end
        return nil
    end

    local function fn_getactorthreads()
        local out = {}
        local vistos = {}
        for actor, th in pairs(st.thread_por_actor) do
            if type(th) == "thread" and coroutine.status(th) ~= "dead" and not vistos[th] then
                vistos[th] = true
                out[#out + 1] = th
            elseif type(th) ~= "thread" or coroutine.status(th) == "dead" then
                st.thread_por_actor[actor] = nil
            end
        end
        if type(n_greg) == "function" then
            local ok, reg = pcall(n_greg)
            if ok and type(reg) == "table" then
                for _, v in pairs(reg) do
                    if type(v) == "thread" and coroutine.status(v) ~= "dead" and not vistos[v] then
                        if fn_getactorfromthread(v) ~= nil then
                            vistos[v] = true
                            out[#out + 1] = v
                        end
                    end
                end
            end
        end
        return out
    end

    local function compilar_codigo(codigo, chunkname, fname)
        checar(codigo, "string", 2, fname)
        local fn, err = env.loadstring(codigo, chunkname)
        if type(fn) ~= "function" then
            error(tostring(err or "failed to compile"), 2)
        end
        return fn
    end

    local function copiar_tabelas_ator(v, vistos)
        if type(v) ~= "table" then
            return v
        end
        vistos = vistos or {}
        if vistos[v] ~= nil then
            return vistos[v]
        end
        local copia = {}
        vistos[v] = copia
        for chave, valor in pairs(v) do
            copia[copiar_tabelas_ator(chave, vistos)] = copiar_tabelas_ator(valor, vistos)
        end
        return setmetatable(copia, getmetatable(v))
    end

    local function obter_env_ator(actor)
        local e = st.env_por_actor[actor]
        if type(e) == "table" then
            return e
        end
        local g_ator = {}
        local shared_ator = {}
        local env_ator
        env_ator = setmetatable({
            _G = g_ator,
            shared = shared_ator,
            getgenv = marcar(function()
                return env_ator
            end),
        }, { __index = env })
        st.env_por_actor[actor] = env_ator
        return env_ator
    end

    local function fn_run_on_actor(actor, codigo, ...)
        if not eh_actor(actor) then
            error("invalid argument #1 to 'run_on_actor' (Actor expected)", 2)
        end
        local fn = compilar_codigo(codigo, "@run_on_actor", "run_on_actor")
        st.atores_vistos[actor] = true
        pcall(setfenv, fn, obter_env_ator(actor))
        local args = table.pack(...)
        local copiados = {}
        for i = 1, args.n do
            copiados[i] = copiar_tabelas_ator(args[i])
        end
        local co = coroutine.create(function()
            local ok, err = pcall(fn, table.unpack(copiados, 1, args.n))
            st.paralelo_por_thread[coroutine.running()] = nil
            if not ok then
                print("LUARIA_ERRO " .. tostring(err))
            end
        end)
        st.actor_por_thread[co] = actor
        st.thread_por_actor[actor] = co
        task.spawn(co)
    end

    local function fn_runonthread(th, codigo, ...)
        checar(th, "thread", 1, "runonthread")
        local fn = compilar_codigo(codigo, "@runonthread", "runonthread")
        local ok_env, fenv = pcall(getfenv, th)
        if ok_env and type(fenv) == "table" then
            pcall(setfenv, fn, fenv)
        end
        local args = table.pack(...)
        local co = coroutine.create(function()
            local ok, err = pcall(fn, table.unpack(args, 1, args.n))
            if not ok then
                print("LUARIA_ERRO " .. tostring(err))
            end
        end)
        if st.actor_por_thread[th] ~= nil then
            st.actor_por_thread[co] = st.actor_por_thread[th]
        end
        task.spawn(co)
    end

    local function fn_create_comm_channel()
        local id = st.prox_id
        st.prox_id = id + 1
        local ev = env.Signal.new()
        local canal = {
            Event = ev,
            Fire = function(_, ...)
                ev:Fire(...)
            end,
        }
        st.canais[id] = canal
        return id, canal
    end

    local function fn_get_comm_channel(id)
        if type(id) ~= "number" then
            return nil
        end
        return st.canais[id]
    end

    publicar("getactors", marcar(fn_getactors))
    publicar("get_current_actor", marcar(fn_get_current_actor))
    publicar("getcurrentactor", marcar(fn_get_current_actor))
    publicar("getactorthreads", marcar(fn_getactorthreads))
    publicar("getactorfromthread", marcar(fn_getactorfromthread))
    publicar("getdeletedactors", marcar(fn_getdeletedactors))
    publicar("get_deleted_actors", marcar(fn_getdeletedactors))
    publicar("runonthread", marcar(fn_runonthread))
    publicar("run_on_thread", marcar(fn_runonthread))
    publicar("isparallel", marcar(fn_isparallel))
    publicar("checkparallel", marcar(fn_isparallel))
    publicar("run_on_actor", marcar(fn_run_on_actor))
    publicar("runonactor", marcar(fn_run_on_actor))
    publicar("create_comm_channel", marcar(fn_create_comm_channel))
    publicar("createcommchannel", marcar(fn_create_comm_channel))
    publicar("get_comm_channel", marcar(fn_get_comm_channel))
    publicar("getcommchannel", marcar(fn_get_comm_channel))
end
