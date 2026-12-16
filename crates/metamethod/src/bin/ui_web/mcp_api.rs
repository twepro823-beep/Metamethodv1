//! Rotas `/api/mcp`: configuração do servidor MCP do Luaria, harness
//! conectados agora e o comando do binário para os exemplos de configuração.

use serde_json::{json, Value};

use metamethod::mcp_config;

use super::servidor::json_de;

/// Caminho do `luaria-mcp` ao lado do binário atual, para os exemplos da UI.
fn comando() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("luaria-mcp")))
        .filter(|p| p.is_file())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "luaria-mcp".into())
}

fn retrato() -> Value {
    let cfg = mcp_config::ler();
    let ferramentas: Vec<Value> = mcp_config::FERRAMENTAS
        .iter()
        .map(|(nome, descricao)| {
            json!({ "nome": nome, "descricao": descricao, "permitido": cfg.permitido(nome) })
        })
        .collect();
    json!({
        "ligado": cfg.ligado,
        "ferramentas": ferramentas,
        "clientes": mcp_config::clientes_conectados(),
        "comando": comando(),
        "config": mcp_config::caminho().display().to_string(),
    })
}

pub fn ler() -> Vec<u8> {
    json_de(200, &retrato())
}

pub fn salvar(corpo: &[u8]) -> Vec<u8> {
    let Ok(novo) = serde_json::from_slice::<Value>(corpo) else {
        return json_de(400, &json!({"ok": false, "erro": "invalid JSON"}));
    };
    let mut cfg = mcp_config::ler();
    cfg.mesclar(&novo);
    match mcp_config::salvar(&cfg) {
        Ok(()) => json_de(200, &retrato()),
        Err(e) => json_de(500, &json!({"ok": false, "erro": e})),
    }
}
