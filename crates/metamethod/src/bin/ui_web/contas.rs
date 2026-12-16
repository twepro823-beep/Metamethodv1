//! Gerenciador de contas, clientes headless, Disable 3D, Anti-AFK e Auto-Rejoin.
//!
//! Os dados ficam em `~/.config/metamethod/contas.json` e os cookies em
//! `~/.config/metamethod/cookies/<id>.cookie` com permissão `0600` (exigida pelo Mocktail).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metamethod::clientes::{classificar as classificar_cliente, listar_clientes, StatusCliente};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::clientes_api::AlvoClientes;
use super::estado::{pasta_config, Comando, Estado};
use super::servidor::json_de;

const ANTI_AFK_LUA: &str = r#"
if getgenv and getgenv()._AntiAfkRunning then return end
if getgenv then getgenv()._AntiAfkRunning = true end
local Players = game:GetService("Players")
local VirtualUser = game:GetService("VirtualUser")
local lp = Players.LocalPlayer
while not lp do
    Players.PlayerAdded:Wait()
    lp = Players.LocalPlayer
end
local function antiAfk()
    pcall(function()
        VirtualUser:CaptureController()
        VirtualUser:ClickButton2(Vector2.new())
    end)
end
lp.Idled:Connect(antiAfk)
task.spawn(function()
    while task.wait(600) do
        antiAfk()
    end
end)
warn("[Anti-AFK] ativado para " .. lp.Name)
"#;

const DISABLE_3D_LUA: &str =
    "pcall(function() game:GetService(\"RunService\"):Set3dRenderingEnabled(false) end)";
const ENABLE_3D_LUA: &str =
    "pcall(function() game:GetService(\"RunService\"):Set3dRenderingEnabled(true) end)";

const COOLDOWN_REJOIN: Duration = Duration::from_secs(8);

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct ConfigContas {
    pub headless: bool,
    pub disable_3d: bool,
    pub anti_afk: bool,
    pub auto_rejoin: bool,
    pub default_place: String,
}

impl Default for ConfigContas {
    fn default() -> Self {
        Self {
            headless: false,
            disable_3d: false,
            anti_afk: true,
            auto_rejoin: true,
            default_place: String::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Conta {
    pub id: String,
    pub label: String,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub user_id: Option<u64>,
    pub cookie_file: String,
    pub place_id: String,
    pub headless: Option<bool>,
    pub auto_rejoin: Option<bool>,
}

impl Default for Conta {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            username: None,
            display_name: None,
            user_id: None,
            cookie_file: String::new(),
            place_id: String::new(),
            headless: None,
            auto_rejoin: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct ArquivoContas {
    config: ConfigContas,
    contas: Vec<Conta>,
}

struct EstadoExecucao {
    dados: ArquivoContas,
    pid_por_conta: HashMap<String, i32>,
    conta_por_pid: HashMap<i32, String>,
    ultimo_place_por_pid: HashMap<i32, u64>,
    ultimo_place_por_conta: HashMap<String, u64>,
    anti_afk_aplicado: HashMap<i32, u64>,
    disable_3d_aplicado: HashMap<i32, bool>,
    parada_manual: HashSet<String>,
    ultimo_relaunch: HashMap<String, Instant>,
    filhos: HashMap<String, Child>,
}

impl EstadoExecucao {
    fn carregar() -> Self {
        Self {
            dados: ler_arquivo_contas(),
            pid_por_conta: HashMap::new(),
            conta_por_pid: HashMap::new(),
            ultimo_place_por_pid: HashMap::new(),
            ultimo_place_por_conta: HashMap::new(),
            anti_afk_aplicado: HashMap::new(),
            disable_3d_aplicado: HashMap::new(),
            parada_manual: HashSet::new(),
            ultimo_relaunch: HashMap::new(),
            filhos: HashMap::new(),
        }
    }
}

static GERENCIADOR: OnceLock<Mutex<EstadoExecucao>> = OnceLock::new();

fn gerenciador() -> &'static Mutex<EstadoExecucao> {
    GERENCIADOR.get_or_init(|| Mutex::new(EstadoExecucao::carregar()))
}

fn caminho_contas() -> PathBuf {
    pasta_config().join("contas.json")
}

fn pasta_cookies() -> PathBuf {
    pasta_config().join("cookies")
}

fn gravar_privado(caminho: &Path, conteudo: &[u8]) -> Result<(), String> {
    if let Some(pai) = caminho.parent() {
        fs::create_dir_all(pai).map_err(|e| e.to_string())?;
    }
    fs::write(caminho, conteudo).map_err(|e| e.to_string())?;
    fs::set_permissions(caminho, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    Ok(())
}

fn ler_arquivo_contas() -> ArquivoContas {
    let Ok(texto) = fs::read_to_string(caminho_contas()) else {
        return ArquivoContas::default();
    };
    serde_json::from_str(&texto).unwrap_or_default()
}

fn salvar_arquivo_contas(dados: &ArquivoContas) -> Result<(), String> {
    let json = serde_json::to_string_pretty(dados).map_err(|e| e.to_string())?;
    gravar_privado(&caminho_contas(), json.as_bytes())
}

pub fn normalizar_cookie(raw: &str) -> String {
    let limpo = raw.trim();
    if let Some(resto) = limpo.strip_prefix(".ROBLOSECURITY=") {
        format!(".ROBLOSECURITY={}", resto.trim())
    } else {
        format!(".ROBLOSECURITY={limpo}")
    }
}

fn extrair_valor_cookie(cookie_linha: &str) -> &str {
    cookie_linha
        .trim()
        .strip_prefix(".ROBLOSECURITY=")
        .unwrap_or(cookie_linha.trim())
}

fn caminho_cookie_mocktail_atual() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let p = PathBuf::from(home)
        .join(".local/share/mocktail/auth/roblox.cookie");
    p.is_file().then_some(p)
}

fn validar_cookie_roblox(cookie_linha: &str) -> Option<(u64, String, String)> {
    let valor = extrair_valor_cookie(cookie_linha);
    if valor.is_empty() {
        return None;
    }
    let saida = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "6",
            "-H",
            &format!("Cookie: .ROBLOSECURITY={valor}"),
            "https://users.roblox.com/v1/users/authenticated",
        ])
        .output()
        .ok()?;
    if !saida.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&saida.stdout).ok()?;
    let id = v.get("id")?.as_u64()?;
    let name = v.get("name")?.as_str()?.to_string();
    let display = v
        .get("displayName")
        .and_then(|d| d.as_str())
        .unwrap_or(&name)
        .to_string();
    Some((id, name, display))
}

pub fn construir_launch_uri(destino: &str) -> Option<String> {
    let d = destino.trim();
    if d.is_empty() {
        return None;
    }
    if d.starts_with("roblox://") || d.starts_with("roblox-player:") {
        return Some(d.to_string());
    }
    if d.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("roblox://experiences/start?placeId={d}"));
    }
    if d.contains("roblox.com/games/") {
        let apos_games = d.split("/games/").nth(1)?;
        let place_id: String = apos_games
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if place_id.is_empty() {
            return None;
        }
        if let Some(code) = d
            .split("privateServerLinkCode=")
            .nth(1)
            .map(|s| s.split('&').next().unwrap_or(""))
            .filter(|s| !s.is_empty())
        {
            return Some(format!(
                "roblox://experiences/start?placeId={place_id}&linkCode={code}"
            ));
        }
        if let Some(code) = d
            .split("accessCode=")
            .nth(1)
            .map(|s| s.split('&').next().unwrap_or(""))
            .filter(|s| !s.is_empty())
        {
            return Some(format!(
                "roblox://experiences/start?placeId={place_id}&accessCode={code}"
            ));
        }
        return Some(format!("roblox://experiences/start?placeId={place_id}"));
    }
    None
}

fn resolver_mocktail_bin() -> Option<String> {
    if let Ok(env_bin) = std::env::var("LUARIA_MOCKTAIL_BIN") {
        if Path::new(&env_bin).is_file() {
            return Some(env_bin);
        }
    }
    for candidato in ["/usr/bin/mocktail", "/tmp/op/mocktail-src/build/mocktail"] {
        if Path::new(candidato).is_file() {
            return Some(candidato.to_string());
        }
    }
    None
}

fn gerar_id_conta() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("acc-{ns:x}")
}

fn lancar_processo_conta(
    conta: &Conta,
    headless: bool,
    destino_override: Option<&str>,
) -> Result<Child, String> {
    let bin = resolver_mocktail_bin()
        .ok_or_else(|| "mocktail binary not found (/usr/bin/mocktail)".to_string())?;
    if !Path::new(&conta.cookie_file).is_file() {
        return Err("cookie file for this account is missing".into());
    }
    let _ = fs::set_permissions(&conta.cookie_file, fs::Permissions::from_mode(0o600));

    let runtime_dir = std::env::temp_dir().join(format!("luaria-runtime-{}", conta.id));
    let _ = fs::create_dir_all(&runtime_dir);
    let _ = fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700));
    if let Ok(entries) = fs::read_dir(&runtime_dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(".external-launch-v1.sock")
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    let mut cmd = Command::new(&bin);
    if headless {
        cmd.arg("--headless");
    }
    if let Some(uri) = destino_override.and_then(construir_launch_uri) {
        cmd.arg("--launch-uri").arg(uri);
    }

    cmd.env("MOCKTAIL_COOKIE_FILE", &conta.cookie_file);
    cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
    if headless {
        cmd.env("MOCKTAIL_HEADLESS", "1");
    }
    let abi_ref = "/usr/share/mocktail/metadata/roblox_host_abi_reference.json";
    if Path::new(abi_ref).is_file() {
        cmd.env("MOCKTAIL_UPDATE_HOST_ABI_REFERENCE", abi_ref);
    }

    let log_dir = std::env::temp_dir().join("metamethod-clients");
    let _ = fs::create_dir_all(&log_dir);
    let log_path = log_dir.join(format!("{}.log", conta.id));
    let log_file = fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let log_err = log_file.try_clone().map_err(|e| e.to_string())?;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    cmd.spawn().map_err(|e| format!("failed to launch mocktail: {e}"))
}

fn executar_no_pid(estado: &Arc<Estado>, pid: i32, codigo: &str) -> Result<(), String> {
    if estado.ocupado.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("executor busy".into());
    }
    let Some(cmd) = estado.comando() else {
        return Err("motor unavailable".into());
    };
    let (tx, rx) = std::sync::mpsc::channel();
    cmd.send(Comando::Executar {
        codigo: codigo.to_string(),
        alvo: AlvoClientes::Pids(vec![pid]),
        resposta: tx,
    })
    .map_err(|_| "motor channel closed".to_string())?;
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(res) if res.ok => Ok(()),
        Ok(res) => Err(res.erro.unwrap_or_else(|| "execution failed".into())),
        Err(_) => Err("timeout executing on client".into()),
    }
}

fn enviar_anexar_pid(estado: &Arc<Estado>, pid: i32) {
    let Some(cmd) = estado.comando() else { return };
    let (tx, rx) = std::sync::mpsc::channel();
    if cmd.send(Comando::AnexarPid { pid, resposta: tx }).is_ok() {
        let _ = rx.recv_timeout(Duration::from_secs(4));
    }
}

fn obter_anexos(estado: &Arc<Estado>) -> Vec<(i32, (bool, Option<u64>))> {
    let Some(cmd) = estado.comando() else {
        return Vec::new();
    };
    let (tx, rx) = std::sync::mpsc::channel();
    if cmd.send(Comando::Clientes { resposta: tx }).is_err() {
        return Vec::new();
    }
    rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()
}

pub fn iniciar_monitor(estado: Arc<Estado>) {
    std::thread::Builder::new()
        .name("luaria-contas-monitor".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            ciclo_monitor(&estado);
        })
        .ok();
}

fn ciclo_monitor(estado: &Arc<Estado>) {
    let vivos = listar_clientes();
    let anexos = obter_anexos(estado);
    let perfis = estado.perfis.lock().unwrap().clone();

    let mut vivos_pids: HashSet<i32> = HashSet::new();
    let mut place_por_pid: HashMap<i32, u64> = HashMap::new();
    for c in &vivos {
        vivos_pids.insert(c.pid);
        let anexo = anexos.iter().find(|(p, _)| *p == c.pid).map(|(_, e)| *e);
        if let StatusCliente::Jogo(place) = classificar_cliente(true, anexo) {
            place_por_pid.insert(c.pid, place);
        }
    }

    let mut acoes_exec: Vec<(i32, &'static str, bool, u64)> = Vec::new();
    let mut para_anexar: Vec<i32> = Vec::new();

    {
        let mut g = gerenciador().lock().unwrap();

        // Limpa processos filhos encerrados.
        let ids_filhos: Vec<String> = g.filhos.keys().cloned().collect();
        for id in ids_filhos {
            let terminou = g
                .filhos
                .get_mut(&id)
                .and_then(|c| c.try_wait().ok())
                .flatten()
                .is_some();
            if terminou {
                g.filhos.remove(&id);
            }
        }

        // Associa clientes vivos às contas conhecidas pelo UserId ou PID filho.
        for c in &vivos {
            if let Some(perfil) = perfis.get(&c.pid) {
                if let Some(acc) = g
                    .dados
                    .contas
                    .iter()
                    .find(|a| a.user_id == Some(perfil.user_id))
                    .map(|a| a.id.clone())
                {
                    g.pid_por_conta.insert(acc.clone(), c.pid);
                    g.conta_por_pid.insert(c.pid, acc);
                }
            }
        }
        let pids_filhos: Vec<(String, i32)> = g
            .filhos
            .iter()
            .map(|(id, ch)| (id.clone(), ch.id() as i32))
            .collect();
        for (id, pid) in pids_filhos {
            if vivos_pids.contains(&pid) {
                g.pid_por_conta.insert(id.clone(), pid);
                g.conta_por_pid.insert(pid, id);
            }
        }

        // Atualiza último PlaceId visto por PID e por conta.
        for (&pid, &place) in &place_por_pid {
            g.ultimo_place_por_pid.insert(pid, place);
            if let Some(acc_id) = g.conta_por_pid.get(&pid).cloned() {
                g.ultimo_place_por_conta.insert(acc_id, place);
            }
        }

        // Auto-anexa clientes gerenciados quando ainda não estão anexados.
        for c in &vivos {
            let eh_gerenciado = g.conta_por_pid.contains_key(&c.pid);
            let ja_anexado = anexos.iter().any(|(p, _)| *p == c.pid);
            if eh_gerenciado && !ja_anexado {
                para_anexar.push(c.pid);
            }
        }

        // Agenda Anti-AFK e Disable 3D para clientes em jogo.
        let cfg_anti_afk = g.dados.config.anti_afk;
        let cfg_disable_3d = g.dados.config.disable_3d;
        for (&pid, &place) in &place_por_pid {
            let ja_anexado = anexos.iter().any(|(p, _)| *p == pid);
            if !ja_anexado {
                continue;
            }
            if cfg_anti_afk && g.anti_afk_aplicado.get(&pid) != Some(&place) {
                acoes_exec.push((pid, ANTI_AFK_LUA, true, place));
            }
            if cfg_disable_3d && g.disable_3d_aplicado.get(&pid) != Some(&true) {
                acoes_exec.push((pid, DISABLE_3D_LUA, false, place));
            }
        }

        // Auto-rejoin para contas cujo cliente caiu/fechou sem parada manual.
        let contas_snap = g.dados.contas.clone();
        let global_rejoin = g.dados.config.auto_rejoin;
        let global_headless = g.dados.config.headless;
        let global_place = g.dados.config.default_place.clone();
        for conta in contas_snap {
            let quer_rejoin = conta.auto_rejoin.unwrap_or(global_rejoin);
            if !quer_rejoin || g.parada_manual.contains(&conta.id) {
                continue;
            }
            let pid_atual = g.pid_por_conta.get(&conta.id).copied();
            let vivo_agora = pid_atual.is_some_and(|p| vivos_pids.contains(&p))
                || g.filhos.contains_key(&conta.id);
            if vivo_agora {
                continue;
            }
            let teve_sessao = pid_atual.is_some()
                || g.ultimo_place_por_conta.contains_key(&conta.id);
            if !teve_sessao {
                continue;
            }
            if let Some(t) = g.ultimo_relaunch.get(&conta.id) {
                if t.elapsed() < COOLDOWN_REJOIN {
                    continue;
                }
            }

            let destino = g
                .ultimo_place_por_conta
                .get(&conta.id)
                .map(|p| p.to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| (!conta.place_id.trim().is_empty()).then(|| conta.place_id.clone()))
                .or_else(|| (!global_place.trim().is_empty()).then(|| global_place.clone()));

            let Some(dest) = destino else { continue };
            let headless = conta.headless.unwrap_or(global_headless);
            g.ultimo_relaunch.insert(conta.id.clone(), Instant::now());
            if let Ok(child) = lancar_processo_conta(&conta, headless, Some(&dest)) {
                let novo_pid = child.id() as i32;
                g.pid_por_conta.insert(conta.id.clone(), novo_pid);
                g.conta_por_pid.insert(novo_pid, conta.id.clone());
                g.filhos.insert(conta.id.clone(), child);
                estado.info(format!(
                    "auto-rejoin: relaunching {} into {}",
                    conta.username.as_deref().unwrap_or(&conta.label),
                    dest
                ));
            }
        }

        // Remove estado de PIDs mortos.
        let mortos: Vec<i32> = g
            .conta_por_pid
            .keys()
            .copied()
            .filter(|p| !vivos_pids.contains(p))
            .collect();
        for p in mortos {
            g.anti_afk_aplicado.remove(&p);
            g.disable_3d_aplicado.remove(&p);
            if let Some(acc) = g.conta_por_pid.remove(&p) {
                if g.pid_por_conta.get(&acc) == Some(&p) {
                    g.pid_por_conta.remove(&acc);
                }
            }
        }
    }

    for pid in para_anexar {
        enviar_anexar_pid(estado, pid);
    }

    for (pid, codigo, eh_afk, place) in acoes_exec {
        if executar_no_pid(estado, pid, codigo).is_ok() {
            let mut g = gerenciador().lock().unwrap();
            if eh_afk {
                g.anti_afk_aplicado.insert(pid, place);
            } else {
                g.disable_3d_aplicado.insert(pid, true);
            }
        }
    }
}

pub fn listar(estado: &Arc<Estado>) -> Vec<u8> {
    let vivos = listar_clientes();
    let anexos = obter_anexos(estado);
    let perfis = estado.perfis.lock().unwrap().clone();

    let mut g = gerenciador().lock().unwrap();
    let pids_vivos: HashSet<i32> = vivos.iter().map(|c| c.pid).collect();

    let contas_json: Vec<Value> = g
        .dados
        .contas
        .iter()
        .map(|a| {
            let pid = g
                .pid_por_conta
                .get(&a.id)
                .copied()
                .filter(|p| pids_vivos.contains(p));
            let last_place = pid
                .and_then(|p| g.ultimo_place_por_pid.get(&p).copied())
                .or_else(|| g.ultimo_place_por_conta.get(&a.id).copied());
            json!({
                "id": a.id,
                "label": a.label,
                "username": a.username,
                "display_name": a.display_name,
                "user_id": a.user_id,
                "place_id": a.place_id,
                "headless": a.headless,
                "auto_rejoin": a.auto_rejoin,
                "has_cookie": Path::new(&a.cookie_file).is_file(),
                "running_pid": pid,
                "last_place_id": last_place,
            })
        })
        .collect();

    let clientes_json: Vec<Value> = vivos
        .iter()
        .map(|c| {
            let anexo = anexos.iter().find(|(p, _)| *p == c.pid).map(|(_, e)| *e);
            let status = classificar_cliente(true, anexo);
            let perfil = perfis.get(&c.pid);
            let place = match status {
                StatusCliente::Jogo(p) => {
                    g.ultimo_place_por_pid.insert(c.pid, p);
                    Some(p)
                }
                _ => g.ultimo_place_por_pid.get(&c.pid).copied(),
            };
            json!({
                "pid": c.pid,
                "nome": perfil.map(|p| &p.nome),
                "display": perfil.and_then(|p| p.display.clone()),
                "user_id": perfil.map(|p| p.user_id),
                "place_id": place,
                "anexado": anexo.is_some(),
                "anti_afk": g.anti_afk_aplicado.contains_key(&c.pid),
                "disable_3d": g.disable_3d_aplicado.get(&c.pid).copied().unwrap_or(false),
                "account_id": g.conta_por_pid.get(&c.pid),
            })
        })
        .collect();

    json_de(
        200,
        &json!({
            "ok": true,
            "config": g.dados.config,
            "contas": contas_json,
            "clientes": clientes_json,
        }),
    )
}

pub fn atualizar_config(estado: &Arc<Estado>, corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };

    let (mudou_3d, novo_3d, aplicacoes_3d) = {
        let mut g = gerenciador().lock().unwrap();
        let old_3d = g.dados.config.disable_3d;
        if let Some(b) = v.get("headless").and_then(|x| x.as_bool()) {
            g.dados.config.headless = b;
        }
        if let Some(b) = v.get("disable_3d").and_then(|x| x.as_bool()) {
            g.dados.config.disable_3d = b;
        }
        if let Some(b) = v.get("anti_afk").and_then(|x| x.as_bool()) {
            g.dados.config.anti_afk = b;
        }
        if let Some(b) = v.get("auto_rejoin").and_then(|x| x.as_bool()) {
            g.dados.config.auto_rejoin = b;
        }
        if let Some(s) = v.get("default_place").and_then(|x| x.as_str()) {
            g.dados.config.default_place = s.trim().to_string();
        }
        if let Err(e) = salvar_arquivo_contas(&g.dados) {
            return json_de(500, &json!({"ok": false, "erro": e}));
        }
        let pids: Vec<i32> = g.ultimo_place_por_pid.keys().copied().collect();
        (old_3d != g.dados.config.disable_3d, g.dados.config.disable_3d, pids)
    };

    if mudou_3d {
        let codigo = if novo_3d { DISABLE_3D_LUA } else { ENABLE_3D_LUA };
        for pid in aplicacoes_3d {
            if executar_no_pid(estado, pid, codigo).is_ok() {
                gerenciador()
                    .lock()
                    .unwrap()
                    .disable_3d_aplicado
                    .insert(pid, novo_3d);
            }
        }
    }

    json_de(200, &json!({"ok": true}))
}

pub fn adicionar(corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };

    let importar_atual = v
        .get("importar_atual")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let cookie_raw = if importar_atual {
        let Some(p) = caminho_cookie_mocktail_atual() else {
            return json_de(404, &json!({"ok": false, "erro": "no saved Mocktail session found"}));
        };
        match fs::read_to_string(&p) {
            Ok(s) => s,
            Err(e) => return json_de(500, &json!({"ok": false, "erro": e.to_string()})),
        }
    } else {
        v.get("cookie")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };

    let cookie = normalizar_cookie(&cookie_raw);
    if extrair_valor_cookie(&cookie).is_empty() {
        return json_de(400, &json!({"ok": false, "erro": "cookie cannot be empty"}));
    }

    let info_roblox = validar_cookie_roblox(&cookie);
    let label_input = v
        .get("label")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let place_id = v
        .get("place_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let id = gerar_id_conta();
    let cookie_path = pasta_cookies().join(format!("{id}.cookie"));
    if let Err(e) = gravar_privado(&cookie_path, cookie.as_bytes()) {
        return json_de(500, &json!({"ok": false, "erro": e}));
    }

    let (user_id, username, display_name) = match info_roblox {
        Some((uid, uname, dname)) => (Some(uid), Some(uname), Some(dname)),
        None => (None, None, None),
    };
    let label = label_input
        .or_else(|| username.clone())
        .unwrap_or_else(|| "Account".into());

    let conta = Conta {
        id,
        label,
        username,
        display_name,
        user_id,
        cookie_file: cookie_path.to_string_lossy().into_owned(),
        place_id,
        headless: v.get("headless").and_then(|x| x.as_bool()),
        auto_rejoin: v.get("auto_rejoin").and_then(|x| x.as_bool()),
    };

    let mut g = gerenciador().lock().unwrap();
    if let Some(uid) = conta.user_id {
        if let Some(existente) = g.dados.contas.iter_mut().find(|a| a.user_id == Some(uid)) {
            let _ = gravar_privado(Path::new(&existente.cookie_file), cookie.as_bytes());
            let _ = fs::remove_file(&cookie_path);
            existente.username = conta.username;
            existente.display_name = conta.display_name;
            if !conta.place_id.is_empty() {
                existente.place_id = conta.place_id;
            }
            if let Err(e) = salvar_arquivo_contas(&g.dados) {
                return json_de(500, &json!({"ok": false, "erro": e}));
            }
            return json_de(200, &json!({"ok": true, "updated": true}));
        }
    }

    g.dados.contas.push(conta);
    if let Err(e) = salvar_arquivo_contas(&g.dados) {
        return json_de(500, &json!({"ok": false, "erro": e}));
    }
    json_de(200, &json!({"ok": true}))
}

pub fn atualizar_conta(corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };
    let Some(id) = v.get("id").and_then(|x| x.as_str()) else {
        return json_de(400, &json!({"ok": false, "erro": "missing id"}));
    };

    let mut g = gerenciador().lock().unwrap();
    let Some(conta) = g.dados.contas.iter_mut().find(|a| a.id == id) else {
        return json_de(404, &json!({"ok": false, "erro": "account not found"}));
    };
    if let Some(l) = v.get("label").and_then(|x| x.as_str()) {
        conta.label = l.trim().to_string();
    }
    if let Some(p) = v.get("place_id").and_then(|x| x.as_str()) {
        conta.place_id = p.trim().to_string();
    }
    if v.get("headless").is_some() {
        conta.headless = v.get("headless").and_then(|x| x.as_bool());
    }
    if v.get("auto_rejoin").is_some() {
        conta.auto_rejoin = v.get("auto_rejoin").and_then(|x| x.as_bool());
    }
    if let Err(e) = salvar_arquivo_contas(&g.dados) {
        return json_de(500, &json!({"ok": false, "erro": e}));
    }
    json_de(200, &json!({"ok": true}))
}

pub fn remover(corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };
    let Some(id) = v.get("id").and_then(|x| x.as_str()) else {
        return json_de(400, &json!({"ok": false, "erro": "missing id"}));
    };

    let mut g = gerenciador().lock().unwrap();
    let Some(pos) = g.dados.contas.iter().position(|a| a.id == id) else {
        return json_de(404, &json!({"ok": false, "erro": "account not found"}));
    };
    let conta = g.dados.contas.remove(pos);
    let _ = fs::remove_file(&conta.cookie_file);
    g.parada_manual.insert(id.to_string());
    if let Some(mut child) = g.filhos.remove(id) {
        let _ = child.kill();
    }
    if let Err(e) = salvar_arquivo_contas(&g.dados) {
        return json_de(500, &json!({"ok": false, "erro": e}));
    }
    json_de(200, &json!({"ok": true}))
}

pub fn lancar(estado: &Arc<Estado>, corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };
    let id = v.get("id").and_then(|x| x.as_str());
    let place_override = v
        .get("place_id")
        .and_then(|x| x.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let mut g = gerenciador().lock().unwrap();
    let cfg = g.dados.config.clone();
    let alvos: Vec<Conta> = match id {
        Some(alvo_id) => match g.dados.contas.iter().find(|a| a.id == alvo_id).cloned() {
            Some(c) => vec![c],
            None => return json_de(404, &json!({"ok": false, "erro": "account not found"})),
        },
        None => g.dados.contas.clone(),
    };
    if alvos.is_empty() {
        return json_de(400, &json!({"ok": false, "erro": "no saved accounts"}));
    }

    let mut iniciados = 0usize;
    let mut erros = Vec::new();
    for conta in alvos {
        if g.filhos.contains_key(&conta.id) {
            continue;
        }
        g.parada_manual.remove(&conta.id);
        let headless = conta.headless.unwrap_or(cfg.headless);
        let destino = place_override
            .map(|s| s.to_string())
            .or_else(|| (!conta.place_id.trim().is_empty()).then(|| conta.place_id.clone()))
            .or_else(|| (!cfg.default_place.trim().is_empty()).then(|| cfg.default_place.clone()));

        match lancar_processo_conta(&conta, headless, destino.as_deref()) {
            Ok(child) => {
                let pid = child.id() as i32;
                g.pid_por_conta.insert(conta.id.clone(), pid);
                g.conta_por_pid.insert(pid, conta.id.clone());
                g.filhos.insert(conta.id.clone(), child);
                g.ultimo_relaunch.insert(conta.id.clone(), Instant::now());
                iniciados += 1;
                estado.info(format!(
                    "launching {} (pid {pid}, headless={headless})",
                    conta.label
                ));
            }
            Err(e) => erros.push(format!("{}: {e}", conta.label)),
        }
    }

    if !erros.is_empty() && iniciados == 0 {
        return json_de(500, &json!({"ok": false, "erro": erros.join("; ")}));
    }
    json_de(200, &json!({"ok": true, "launched": iniciados, "errors": erros}))
}

pub fn parar(corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };
    let id = v.get("id").and_then(|x| x.as_str());

    let mut g = gerenciador().lock().unwrap();
    let ids: Vec<String> = match id {
        Some(alvo_id) => vec![alvo_id.to_string()],
        None => g.dados.contas.iter().map(|a| a.id.clone()).collect(),
    };
    for alvo in ids {
        g.parada_manual.insert(alvo.clone());
        if let Some(mut child) = g.filhos.remove(&alvo) {
            let _ = child.kill();
            let _ = child.wait();
        } else if let Some(pid) = g.pid_por_conta.remove(&alvo) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            g.conta_por_pid.remove(&pid);
        }
    }
    json_de(200, &json!({"ok": true}))
}

pub fn acao_cliente(estado: &Arc<Estado>, corpo: &[u8]) -> Vec<u8> {
    let Ok(v) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };
    let Some(pid) = v.get("pid").and_then(|x| x.as_i64()).map(|p| p as i32) else {
        return json_de(400, &json!({"ok": false, "erro": "missing pid"}));
    };
    let Some(acao) = v.get("acao").and_then(|x| x.as_str()) else {
        return json_de(400, &json!({"ok": false, "erro": "missing acao"}));
    };

    match acao {
        "disable_3d" => match executar_no_pid(estado, pid, DISABLE_3D_LUA) {
            Ok(()) => {
                gerenciador().lock().unwrap().disable_3d_aplicado.insert(pid, true);
                json_de(200, &json!({"ok": true}))
            }
            Err(e) => json_de(500, &json!({"ok": false, "erro": e})),
        },
        "enable_3d" => match executar_no_pid(estado, pid, ENABLE_3D_LUA) {
            Ok(()) => {
                gerenciador().lock().unwrap().disable_3d_aplicado.insert(pid, false);
                json_de(200, &json!({"ok": true}))
            }
            Err(e) => json_de(500, &json!({"ok": false, "erro": e})),
        },
        "anti_afk" => match executar_no_pid(estado, pid, ANTI_AFK_LUA) {
            Ok(()) => {
                let place = {
                    let g = gerenciador().lock().unwrap();
                    g.ultimo_place_por_pid.get(&pid).copied().unwrap_or(0)
                };
                gerenciador().lock().unwrap().anti_afk_aplicado.insert(pid, place);
                json_de(200, &json!({"ok": true}))
            }
            Err(e) => json_de(500, &json!({"ok": false, "erro": e})),
        },
        "rejoin" => {
            let place_opt = {
                let g = gerenciador().lock().unwrap();
                g.ultimo_place_por_pid.get(&pid).copied()
            };
            let Some(place) = place_opt else {
                return json_de(400, &json!({"ok": false, "erro": "no known PlaceId for this pid"}));
            };
            let lua = format!(
                "game:GetService(\"TeleportService\"):Teleport({place}, game:GetService(\"Players\").LocalPlayer)"
            );
            match executar_no_pid(estado, pid, &lua) {
                Ok(()) => json_de(200, &json!({"ok": true})),
                Err(e) => json_de(500, &json!({"ok": false, "erro": e})),
            }
        }
        "kill" => {
            {
                let mut g = gerenciador().lock().unwrap();
                if let Some(acc) = g.conta_por_pid.get(&pid).cloned() {
                    g.parada_manual.insert(acc.clone());
                    if let Some(mut ch) = g.filhos.remove(&acc) {
                        let _ = ch.kill();
                        let _ = ch.wait();
                    }
                }
            }
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            json_de(200, &json!({"ok": true}))
        }
        _ => json_de(400, &json!({"ok": false, "erro": "unknown action"})),
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn normaliza_cookie_com_e_sem_prefixo() {
        assert_eq!(normalizar_cookie("  abc123  "), ".ROBLOSECURITY=abc123");
        assert_eq!(
            normalizar_cookie(".ROBLOSECURITY=xyz "),
            ".ROBLOSECURITY=xyz"
        );
    }

    #[test]
    fn constroi_launch_uri_de_place_link_e_uri() {
        assert_eq!(
            construir_launch_uri("2753915549").as_deref(),
            Some("roblox://experiences/start?placeId=2753915549")
        );
        assert_eq!(
            construir_launch_uri("https://www.roblox.com/games/2753915549/Blox-Fruits?privateServerLinkCode=12345").as_deref(),
            Some("roblox://experiences/start?placeId=2753915549&linkCode=12345")
        );
        assert_eq!(
            construir_launch_uri("roblox://experiences/start?placeId=7449423635").as_deref(),
            Some("roblox://experiences/start?placeId=7449423635")
        );
        assert_eq!(construir_launch_uri("   "), None);
    }

    #[test]
    fn config_contas_round_trip() {
        let cfg = ConfigContas {
            headless: true,
            disable_3d: true,
            anti_afk: true,
            auto_rejoin: false,
            default_place: "2753915549".into(),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let lido: ConfigContas = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, lido);
    }
}
