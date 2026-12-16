//! Configuração do servidor MCP do Luaria (`~/.config/metamethod/mcp.json`).
//!
//! O `luaria-mcp` lê este arquivo ao subir (ligado/desligado e permissões por
//! ferramenta) e a UI web o edita pela rota `/api/mcp`. Fica na lib para os
//! dois lados usarem a mesma lista de ferramentas e o mesmo formato.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Ferramentas expostas pelo `luaria-mcp` (nome, descrição curta para a UI).
pub const FERRAMENTAS: &[(&str, &str)] = &[
    ("list_clients", "Roblox/Tipsy/Mocktail clients running"),
    ("get_client_events", "Recent client crash/closure events"),
    ("list_workspace", "Files in Workspace, Scripts or AutoExec"),
    ("read_workspace_file", "Read a workspace file"),
    ("write_workspace_file", "Write a workspace file"),
    ("delete_workspace_file", "Delete a workspace file"),
    ("run_workspace_script", "Run a workspace script in the client"),
    ("read_client_logs", "Tail the Roblox client log"),
    ("resolve_anchors", "Resolve engine anchors in libroblox.so"),
    ("execute_luau", "Execute Luau in the live client"),
    ("inspect_game_tree", "Inspect the game instance tree"),
    ("list_live_scripts", "List scripts loaded in the client"),
    ("decompile_script", "Decompile a live script"),
    ("get_game_state", "Current game/menu state"),
    ("search_instances", "Search instances by name/class"),
    ("get_instance_properties", "Read instance properties"),
    ("get_script_strings", "Extract strings from script bytecode"),
    ("search_gc", "Search the Lua GC for objects"),
    ("save_model", "Save an instance tree to a file"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigMcp {
    #[serde(default = "ligado_padrao")]
    pub ligado: bool,
    /// `false` = ferramenta negada. Ausente = permitida.
    #[serde(default)]
    pub permissoes: BTreeMap<String, bool>,
}

fn ligado_padrao() -> bool {
    true
}

impl Default for ConfigMcp {
    fn default() -> Self {
        Self { ligado: true, permissoes: BTreeMap::new() }
    }
}

impl ConfigMcp {
    pub fn permitido(&self, ferramenta: &str) -> bool {
        self.permissoes.get(ferramenta).copied().unwrap_or(true)
    }

    /// Mescla uma atualização parcial vinda da UI (só as chaves presentes).
    pub fn mesclar(&mut self, novo: &serde_json::Value) {
        if let Some(v) = novo.get("ligado").and_then(|v| v.as_bool()) {
            self.ligado = v;
        }
        if let Some(mapa) = novo.get("permissoes").and_then(|v| v.as_object()) {
            for (nome, valor) in mapa {
                match valor.as_bool() {
                    Some(true) => {
                        self.permissoes.remove(nome);
                    }
                    Some(false) => {
                        self.permissoes.insert(nome.clone(), false);
                    }
                    None => {}
                }
            }
        }
    }
}

pub fn caminho() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".config/metamethod/mcp.json")
}

pub fn ler() -> ConfigMcp {
    std::fs::read_to_string(caminho())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn salvar(cfg: &ConfigMcp) -> Result<(), String> {
    let destino = caminho();
    if let Some(pai) = destino.parent() {
        std::fs::create_dir_all(pai).map_err(|e| format!("config: {e}"))?;
    }
    let texto = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    let tmp = destino.with_extension("json.tmp");
    std::fs::write(&tmp, texto + "\n").map_err(|e| format!("write: {e}"))?;
    std::fs::rename(&tmp, &destino).map_err(|e| format!("rename: {e}"))
}

/// Uma CLI conectada: um processo `luaria-mcp` vivo e quem o subiu.
#[derive(Debug, Clone, Serialize)]
pub struct ClienteMcp {
    pub pid: i32,
    /// Nome do processo pai (opencode, claude, cursor…).
    pub harness: String,
    pub cmdline: String,
}

fn nome_do_processo(pid: i32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let arg0 = cmdline.split(|b| *b == 0).next().unwrap_or_default();
    let texto = String::from_utf8_lossy(arg0);
    let nome = texto.rsplit('/').next().unwrap_or("").to_string();
    if !nome.is_empty() {
        return Some(nome);
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string())
}

/// Processos `luaria-mcp` vivos agora, com o harness que os iniciou.
pub fn clientes_conectados() -> Vec<ClienteMcp> {
    let mut saida = Vec::new();
    let Ok(entradas) = std::fs::read_dir("/proc") else {
        return saida;
    };
    let meu = std::process::id() as i32;
    for entrada in entradas.flatten() {
        let Some(pid) = entrada.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        if pid == meu {
            continue;
        }
        let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if cmd.is_empty() {
            continue;
        }
        let args: Vec<String> = cmd
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let eh_mcp = args.iter().any(|a| a.rsplit('/').next() == Some("luaria-mcp"));
        if !eh_mcp {
            continue;
        }
        let harness = pai_de(pid).and_then(nome_do_processo).unwrap_or_else(|| "?".into());
        saida.push(ClienteMcp { pid, harness, cmdline: args.join(" ") });
    }
    saida.sort_by_key(|c| c.pid);
    saida
}

/// ppid do processo, lido do campo 4 de `/proc/<pid>/stat`.
fn pai_de(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let resto = stat.rsplit_once(") ")?.1;
    resto.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn padrao_permite_tudo_e_mesclar_nega_so_o_pedido() {
        let mut cfg = ConfigMcp::default();
        assert!(cfg.permitido("execute_luau"));
        cfg.mesclar(&serde_json::json!({"permissoes": {"execute_luau": false}}));
        assert!(!cfg.permitido("execute_luau"));
        assert!(cfg.permitido("search_gc"));
        cfg.mesclar(&serde_json::json!({"permissoes": {"execute_luau": true}, "ligado": false}));
        assert!(cfg.permitido("execute_luau"));
        assert!(!cfg.ligado);
    }

    #[test]
    fn json_invalido_cai_no_padrao() {
        let cfg: ConfigMcp = serde_json::from_str("{}").unwrap();
        assert!(cfg.ligado);
        assert!(cfg.permissoes.is_empty());
    }

    #[test]
    fn pai_e_lido_do_proc() {
        let pid = std::process::id() as i32;
        assert!(pai_de(pid).is_some_and(|p| p > 0));
    }
}
