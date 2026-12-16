//! Servidor MCP (Model Context Protocol, JSON-RPC 2.0 sobre stdio) do Luaria.
//!
//! Expõe ferramentas de inspeção do Workspace, logs do cliente Roblox, scripts
//! decompilados, execução Luau ao vivo, árvore de instâncias e resolução estática
//! de âncoras no `libroblox.so`.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use metamethod::arquivos;
use metamethod::clientes;
use metamethod::eh_frame::Indice;
use metamethod::elf::Elf;
use metamethod::engine::{self, Motor};
use metamethod::opcodes;
use metamethod::ponte::{self, ErroPonte, Vigia};
use metamethod::vm;
use metamethod::xref::XrefTable;

const PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_READ_BYTES: usize = 256 * 1024;
const MAX_EVENTOS_CLIENTE: usize = 32;

static HANDSHAKE_OK: AtomicBool = AtomicBool::new(false);
static EVENTOS_CLIENTE: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();
static SAIDA_STDIO: OnceLock<Arc<Mutex<io::BufWriter<io::Stdout>>>> = OnceLock::new();

fn eventos_store() -> &'static Mutex<Vec<Value>> {
    EVENTOS_CLIENTE.get_or_init(|| Mutex::new(Vec::new()))
}

fn enviar_json_stdio(val: &Value) -> bool {
    let Some(mtx) = SAIDA_STDIO.get() else {
        return false;
    };
    let Ok(mut w) = mtx.lock() else {
        return false;
    };
    if serde_json::to_writer(&mut *w, val).is_err() {
        return false;
    }
    w.write_all(b"\n").is_ok() && w.flush().is_ok()
}

fn pid_vivo(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(stat) = fs::read_to_string(stat_path) else {
        return false;
    };
    // Campo 3 (após ') ') é o estado; 'Z' = zumbi (morto).
    if let Some((_, resto)) = stat.rsplit_once(") ") {
        if resto.starts_with('Z') || resto.starts_with('X') {
            return false;
        }
    }
    true
}

fn ultimas_linhas_log(n: usize) -> String {
    let path = caminho_log_padrao();
    let Ok(bytes) = fs::read(&path) else {
        return String::new();
    };
    let txt = String::from_utf8_lossy(&bytes);
    let mut linhas: Vec<&str> = txt.lines().collect();
    if linhas.len() > n {
        linhas = linhas.split_off(linhas.len() - n);
    }
    linhas.join("\n")
}

fn registrar_evento_morte(pid: i32, motivo: &str) -> Value {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let log_tail = ultimas_linhas_log(25);
    let crash_suspeito = log_tail.contains("SIGSEGV")
        || log_tail.contains("SIGABRT")
        || log_tail.contains("Fatal")
        || log_tail.contains("Crash")
        || motivo.contains("during");
    let tipo = if crash_suspeito { "client_crashed" } else { "client_closed_or_crashed" };
    let ev = json!({
        "event": tipo,
        "pid": pid,
        "timestamp": ts,
        "summary": format!("Roblox client pid {pid} {motivo}"),
        "log_tail": log_tail,
    });
    if let Ok(mut guard) = eventos_store().lock() {
        // Evita duplicar o mesmo PID em sequência imediata.
        let ja_existe = guard.last().and_then(|v| v.get("pid")).and_then(|v| v.as_i64()) == Some(pid as i64);
        if !ja_existe {
            guard.push(ev.clone());
            if guard.len() > MAX_EVENTOS_CLIENTE {
                let excesso = guard.len() - MAX_EVENTOS_CLIENTE;
                guard.drain(0..excesso);
            }
        }
    }
    if HANDSHAKE_OK.load(Ordering::Relaxed) {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {
                "level": "error",
                "logger": "metamethod-mcp",
                "data": ev,
            }
        });
        let _ = enviar_json_stdio(&notif);
    }
    ev
}

fn iniciar_monitor_cliente() {
    std::thread::spawn(|| {
        let mut conhecidos: HashSet<i32> = clientes::listar_clientes()
            .into_iter()
            .map(|c| c.pid)
            .collect();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let atuais: HashSet<i32> = clientes::listar_clientes()
                .into_iter()
                .map(|c| c.pid)
                .collect();
            for pid in conhecidos.difference(&atuais) {
                if !pid_vivo(*pid) {
                    registrar_evento_morte(*pid, "closed or crashed (process exited)");
                }
            }
            conhecidos = atuais;
        }
    });
}

fn main() {
    // Ligado/desligado e permissões vêm das configurações do Luaria.
    let cfg = metamethod::mcp_config::ler();
    if !cfg.ligado {
        eprintln!(
            "[metamethod-mcp] disabled in MetaMethod settings ({})",
            metamethod::mcp_config::caminho().display()
        );
        std::process::exit(0);
    }

    let _ = SAIDA_STDIO.set(Arc::new(Mutex::new(io::BufWriter::new(io::stdout()))));
    iniciar_monitor_cliente();

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut linha = String::new();

    loop {
        linha.clear();
        match reader.read_line(&mut linha) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("[luaria-mcp] stdin read error: {e}");
                break;
            }
        }
        let trimmed = linha.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = processar_mensagem(trimmed) {
            if !enviar_json_stdio(&resp) {
                break;
            }
        }
    }
}

/// Processa uma linha JSON-RPC 2.0. Notificações (sem `id`) retornam `None`.
fn processar_mensagem(raw: &str) -> Option<Value> {
    let req: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {e}") }
            }));
        }
    };

    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" {
        HANDSHAKE_OK.store(true, Ordering::Relaxed);
    }

    // Notificações não recebem resposta.
    let Some(id) = id else {
        return None;
    };

    let resultado = match method {
        "initialize" => {
            HANDSHAKE_OK.store(true, Ordering::Relaxed);
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "logging": {},
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "metamethod-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": definicoes_ferramentas() })),
        "tools/call" => Ok(executar_ferramenta(&params)),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };

    match resultado {
        Ok(res) => Some(json!({ "jsonrpc": "2.0", "id": id, "result": res })),
        Err((code, msg)) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        })),
    }
}

fn definicoes_ferramentas() -> Vec<Value> {
    vec![
        json!({
            "name": "list_clients",
            "description": "List running Roblox/Tipsy/Mocktail client processes, active payload path, and latest client log path.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_workspace",
            "description": "List files and directories inside Luaria's Workspace, Scripts, or AutoExec folder.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": {
                        "type": "string",
                        "enum": ["Workspace", "Scripts", "AutoExec"],
                        "description": "Root folder (default: Workspace)."
                    },
                    "subdir": {
                        "type": "string",
                        "description": "Optional relative subdirectory inside root."
                    },
                    "recursive": {
                        "type": "boolean",
                        "description": "Recurse into subdirectories (default: true)."
                    },
                    "max_entries": {
                        "type": "integer",
                        "description": "Maximum entries to return (default: 200)."
                    }
                }
            }
        }),
        json!({
            "name": "read_workspace_file",
            "description": "Read a file inside Luaria's Workspace, Scripts, or AutoExec folder (optionally sliced by line range).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path inside the selected root."
                    },
                    "root": {
                        "type": "string",
                        "enum": ["Workspace", "Scripts", "AutoExec"],
                        "description": "Root folder (default: Workspace)."
                    },
                    "start_line": {
                        "type": "integer",
                        "description": "1-based start line (inclusive)."
                    },
                    "end_line": {
                        "type": "integer",
                        "description": "1-based end line (inclusive)."
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "write_workspace_file",
            "description": "Create or overwrite a file inside Luaria's Workspace, Scripts, or AutoExec folder.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path inside the selected root."
                    },
                    "content": {
                        "type": "string",
                        "description": "UTF-8 file content to write."
                    },
                    "root": {
                        "type": "string",
                        "enum": ["Workspace", "Scripts", "AutoExec"],
                        "description": "Root folder (default: Workspace)."
                    }
                },
                "required": ["path", "content"]
            }
        }),
        json!({
            "name": "read_client_logs",
            "description": "Read the tail of the latest Roblox/Tipsy/Mocktail client log, optionally filtered by substring or errors only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "integer",
                        "description": "Number of lines from the end (default: 100, max: 1000)."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Case-insensitive substring filter."
                    },
                    "errors_only": {
                        "type": "boolean",
                        "description": "Only show warning/error lines (default: false)."
                    },
                    "log_path": {
                        "type": "string",
                        "description": "Optional explicit log file path."
                    }
                }
            }
        }),
        json!({
            "name": "resolve_anchors",
            "description": "Resolve Luau/Roblox engine anchors, scramble tables, and verification site from the active libroblox.so (or a given path).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "payload_path": {
                        "type": "string",
                        "description": "Optional path to libroblox.so; defaults to active Tipsy/Mocktail payload."
                    }
                }
            }
        }),
        json!({
            "name": "execute_luau",
            "description": "Execute Luau code inside a running Roblox client and capture print/warn output, return values, or errors from the client log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Luau source code to execute."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID (defaults to auto-detect)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "description": "Timeout in milliseconds to wait for captured output (default: 5000)."
                    }
                },
                "required": ["code"]
            }
        }),
        json!({
            "name": "inspect_game_tree",
            "description": "Inspect children and properties of an Instance path (e.g. 'game', 'workspace', 'game.Players.LocalPlayer') on the live Roblox client.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Dot-separated DataModel path (default: 'game')."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    },
                    "max_children": {
                        "type": "integer",
                        "description": "Maximum children to list (default: 100)."
                    }
                }
            }
        }),
        json!({
            "name": "list_live_scripts",
            "description": "List scripts in the live Roblox client via getscripts()/getrunningscripts()/getloadedmodules().",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": {
                        "type": "string",
                        "enum": ["all", "running", "modules"],
                        "description": "Which script set to query (default: all)."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter on script FullName."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum scripts to return (default: 100)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    }
                }
            }
        }),
        json!({
            "name": "decompile_script",
            "description": "Decompile a live LocalScript/ModuleScript at a DataModel path (using decompile() or fallback bytecode/constants/protos inspection), optionally saving to Workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Dot-separated DataModel path to the script (e.g. 'game.Players.LocalPlayer.PlayerScripts.ChatScript')."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    },
                    "save_to_workspace": {
                        "type": "string",
                        "description": "Optional relative filename in Workspace to save the decompiled output."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "description": "Timeout in milliseconds (default: 10000)."
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "get_client_events",
            "description": "Return recent client crash/closure events detected by the background monitor along with currently alive client PIDs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "clear": {
                        "type": "boolean",
                        "description": "Clear recorded events after reading (default: false)."
                    }
                }
            }
        }),
        json!({
            "name": "delete_workspace_file",
            "description": "Delete a file inside Luaria's Workspace, Scripts, or AutoExec folder.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path inside the selected root."
                    },
                    "root": {
                        "type": "string",
                        "enum": ["Workspace", "Scripts", "AutoExec"],
                        "description": "Root folder (default: Workspace)."
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "run_workspace_script",
            "description": "Read a Luau script file from Workspace, Scripts, or AutoExec and execute it in the live Roblox client.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path inside the selected root."
                    },
                    "root": {
                        "type": "string",
                        "enum": ["Workspace", "Scripts", "AutoExec"],
                        "description": "Root folder (default: Workspace)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "description": "Timeout in milliseconds (default: 5000)."
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "get_game_state",
            "description": "Get live PlaceId, JobId, GameId, LocalPlayer info/position, and log tracker state (in-game / transitioning).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    }
                }
            }
        }),
        json!({
            "name": "search_instances",
            "description": "Search descendants in the live DataModel by name/path substring and/or Roblox ClassName (e.g. RemoteEvent, RemoteFunction, ModuleScript).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring to match against Name or FullName."
                    },
                    "class_name": {
                        "type": "string",
                        "description": "Optional Roblox class filter via IsA(class_name)."
                    },
                    "root_path": {
                        "type": "string",
                        "description": "Dot-separated root DataModel path to search under (default: 'game')."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum results to return (default: 100, max: 500)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    }
                }
            }
        }),
        json!({
            "name": "get_instance_properties",
            "description": "Inspect an Instance's ClassName, FullName, Parent, Attributes, Tags, and common readable properties safely.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Dot-separated DataModel path to the Instance."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "get_script_strings",
            "description": "Extract unique printable strings/constants from a live script's bytecode (fast, crash-safe alternative when decompile is empty or truncated).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Dot-separated DataModel path to the script."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter."
                    },
                    "min_len": {
                        "type": "integer",
                        "description": "Minimum string length (default: 4)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum strings to return (default: 200, max: 1000)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "search_gc",
            "description": "Safely scan getgc(true) tables using pcall(rawget) to find loaded game modules/tables by key name without triggering __index errors.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "description": "Key name to look up via rawget(t, key)."
                    },
                    "value_type": {
                        "type": "string",
                        "description": "Optional Luau type/typeof filter for the key's value (e.g. 'function', 'table', 'Instance')."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum matching tables to return (default: 25, max: 100)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    }
                },
                "required": ["key"]
            }
        }),
        json!({
            "name": "save_model",
            "description": "Save a specific Instance/Model from the live Roblox DataModel using DexSerializer (SafeMode=false) into Luaria's Workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Dot-separated DataModel path to the Model/Instance (e.g. 'workspace.Map.Shop')."
                    },
                    "file_name": {
                        "type": "string",
                        "description": "Optional output name (defaults to sanitized Instance Name)."
                    },
                    "binary": {
                        "type": "boolean",
                        "description": "Save as binary .rbxm (true, default) or XML .rbxmx (false)."
                    },
                    "decompile": {
                        "type": "boolean",
                        "description": "Decompile scripts inside the model (default: true)."
                    },
                    "nil_instances": {
                        "type": "boolean",
                        "description": "Include nil instances (default: false)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Optional target client PID."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "description": "Timeout in milliseconds (default: 30000)."
                    }
                },
                "required": ["path"]
            }
        }),
    ]
}

fn executar_ferramenta(params: &Value) -> Value {
    let nome = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

    if !metamethod::mcp_config::ler().permitido(nome) {
        return json!({
            "content": [{ "type": "text", "text": format!("Tool '{nome}' is denied in Luaria settings.") }],
            "isError": true
        });
    }

    let res = match nome {
        "list_clients" => tool_list_clients(),
        "get_client_events" => tool_get_client_events(&args),
        "list_workspace" => tool_list_workspace(&args),
        "read_workspace_file" => tool_read_workspace_file(&args),
        "write_workspace_file" => tool_write_workspace_file(&args),
        "read_client_logs" => tool_read_client_logs(&args),
        "resolve_anchors" => tool_resolve_anchors(&args),
        "execute_luau" => tool_execute_luau(&args),
        "inspect_game_tree" => tool_inspect_game_tree(&args),
        "list_live_scripts" => tool_list_live_scripts(&args),
        "decompile_script" => tool_decompile_script(&args),
        "delete_workspace_file" => tool_delete_workspace_file(&args),
        "run_workspace_script" => tool_run_workspace_script(&args),
        "get_game_state" => tool_get_game_state(&args),
        "search_instances" => tool_search_instances(&args),
        "get_instance_properties" => tool_get_instance_properties(&args),
        "get_script_strings" => tool_get_script_strings(&args),
        "search_gc" => tool_search_gc(&args),
        "save_model" => tool_save_model(&args),
        _ => Err(format!("Unknown tool: {nome}")),
    };

    match res {
        Ok(texto) => json!({
            "content": [{ "type": "text", "text": texto }],
            "isError": false
        }),
        Err(erro) => json!({
            "content": [{ "type": "text", "text": erro }],
            "isError": true
        }),
    }
}

fn tool_get_client_events(args: &Value) -> Result<String, String> {
    let clear = args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    let eventos = if let Ok(mut guard) = eventos_store().lock() {
        let copy = guard.clone();
        if clear {
            guard.clear();
        }
        copy
    } else {
        Vec::new()
    };
    let vivos: Vec<i32> = clientes::listar_clientes().into_iter().map(|c| c.pid).collect();
    serde_json::to_string_pretty(&json!({
        "alive_pids": vivos,
        "events": eventos,
    }))
    .map_err(|e| e.to_string())
}

fn raiz_para(nome: Option<&str>) -> Result<PathBuf, String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let cfg = PathBuf::from(home).join(".config/metamethod");
    match nome.unwrap_or("Workspace") {
        "Workspace" => Ok(arquivos::raiz_padrao()),
        "Scripts" => Ok(cfg.join("Scripts")),
        "AutoExec" => Ok(cfg.join("AutoExec")),
        outra => Err(format!("Invalid root '{outra}' (expected Workspace, Scripts, or AutoExec)")),
    }
}

fn caminho_log_padrao() -> PathBuf {
    metamethod::estado_jogo::caminho_log_cliente()
}

fn tool_list_clients() -> Result<String, String> {
    let lista: Vec<Value> = clientes::listar_clientes()
        .into_iter()
        .map(|c| {
            json!({
                "pid": c.pid,
                "exec_start": format!("{:#x}", c.inicio),
                "exec_size": c.tam_exec,
            })
        })
        .collect();
    let recent_events = eventos_store()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let out = json!({
        "clients": lista,
        "recent_events": recent_events,
        "active_payload": metamethod::payload_ativo().map(|p| p.display().to_string()),
        "latest_log": caminho_log_padrao().display().to_string(),
        "workspace_root": arquivos::raiz_padrao().display().to_string(),
    });
    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
}

fn coletar_entradas(
    raiz: &Path,
    atual: &Path,
    recursivo: bool,
    limite: usize,
    out: &mut Vec<Value>,
) {
    if out.len() >= limite {
        return;
    }
    let Ok(rd) = fs::read_dir(atual) else { return };
    let mut itens: Vec<_> = rd.flatten().collect();
    itens.sort_by_key(|e| e.file_name());
    for entrada in itens {
        if out.len() >= limite {
            break;
        }
        let path = entrada.path();
        let Ok(rel) = path.strip_prefix(raiz) else { continue };
        let Ok(meta) = entrada.metadata() else { continue };
        let is_dir = meta.is_dir();
        out.push(json!({
            "path": rel.to_string_lossy(),
            "type": if is_dir { "dir" } else { "file" },
            "size": if is_dir { 0 } else { meta.len() },
        }));
        if is_dir && recursivo {
            coletar_entradas(raiz, &path, recursivo, limite, out);
        }
    }
}

fn tool_list_workspace(args: &Value) -> Result<String, String> {
    let raiz = raiz_para(args.get("root").and_then(|v| v.as_str()))?;
    fs::create_dir_all(&raiz).map_err(|e| format!("Failed to create root: {e}"))?;

    let inicio = match args.get("subdir").and_then(|v| v.as_str()) {
        Some(sub) if !sub.is_empty() => {
            arquivos::resolver(&raiz, sub).ok_or_else(|| "Invalid subdir path".to_string())?
        }
        _ => raiz.clone(),
    };
    if !inicio.is_dir() {
        return Err(format!("Directory does not exist: {}", inicio.display()));
    }
    let recursivo = args.get("recursive").and_then(|v| v.as_bool()).unwrap_or(true);
    let limite = args
        .get("max_entries")
        .and_then(|v| v.as_u64())
        .unwrap_or(200)
        .clamp(1, 2000) as usize;

    let mut entradas = Vec::new();
    coletar_entradas(&raiz, &inicio, recursivo, limite, &mut entradas);
    serde_json::to_string_pretty(&json!({
        "root": raiz.display().to_string(),
        "count": entradas.len(),
        "entries": entradas,
    }))
    .map_err(|e| e.to_string())
}

fn tool_read_workspace_file(args: &Value) -> Result<String, String> {
    let raiz = raiz_para(args.get("root").and_then(|v| v.as_str()))?;
    let rel = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let alvo = arquivos::resolver(&raiz, rel).ok_or_else(|| "Invalid path".to_string())?;
    if !alvo.is_file() {
        return Err(format!("File not found: {rel}"));
    }
    let bytes = fs::read(&alvo).map_err(|e| format!("Read failed: {e}"))?;
    let texto = if bytes.len() > MAX_READ_BYTES {
        String::from_utf8_lossy(&bytes[..MAX_READ_BYTES]).into_owned()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };

    let start = args.get("start_line").and_then(|v| v.as_u64()).map(|n| n.max(1) as usize);
    let end = args.get("end_line").and_then(|v| v.as_u64()).map(|n| n.max(1) as usize);
    if start.is_some() || end.is_some() {
        let s = start.unwrap_or(1);
        let e = end.unwrap_or(usize::MAX);
        let linhas: Vec<String> = texto
            .lines()
            .enumerate()
            .filter_map(|(i, l)| {
                let ln = i + 1;
                (ln >= s && ln <= e).then(|| format!("{ln}: {l}"))
            })
            .collect();
        return Ok(linhas.join("\n"));
    }
    Ok(texto)
}

fn tool_write_workspace_file(args: &Value) -> Result<String, String> {
    let raiz = raiz_para(args.get("root").and_then(|v| v.as_str()))?;
    fs::create_dir_all(&raiz).map_err(|e| format!("Failed to create root: {e}"))?;
    let rel = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let conteudo = args
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: content".to_string())?;
    let alvo = arquivos::resolver(&raiz, rel).ok_or_else(|| "Invalid path".to_string())?;
    if let Some(pai) = alvo.parent() {
        fs::create_dir_all(pai).map_err(|e| format!("Create parent failed: {e}"))?;
    }
    fs::write(&alvo, conteudo.as_bytes()).map_err(|e| format!("Write failed: {e}"))?;
    Ok(format!("Wrote {} bytes to {}", conteudo.len(), alvo.display()))
}

fn tool_read_client_logs(args: &Value) -> Result<String, String> {
    let path = match args.get("log_path").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => caminho_log_padrao(),
    };
    if !path.is_file() {
        return Err(format!("Log file not found: {}", path.display()));
    }
    let limite = args
        .get("lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(100)
        .clamp(1, 1000) as usize;
    let filtro = args.get("filter").and_then(|v| v.as_str()).map(|s| s.to_lowercase());
    let errors_only = args.get("errors_only").and_then(|v| v.as_bool()).unwrap_or(false);

    let conteudo = fs::read(&path).map_err(|e| format!("Failed to read log: {e}"))?;
    let texto = String::from_utf8_lossy(&conteudo);
    let mut filtradas: Vec<&str> = texto
        .lines()
        .filter(|l| {
            if errors_only
                && !l.contains("Error")
                && !l.contains("Warning")
                && !l.contains("CreatorError")
            {
                return false;
            }
            if let Some(ref f) = filtro {
                return l.to_lowercase().contains(f);
            }
            true
        })
        .collect();
    if filtradas.len() > limite {
        filtradas = filtradas.split_off(filtradas.len() - limite);
    }
    Ok(format!(
        "# Log: {} ({} lines shown)\n{}",
        path.display(),
        filtradas.len(),
        filtradas.join("\n")
    ))
}

fn tool_resolve_anchors(args: &Value) -> Result<String, String> {
    let caminho = match args.get("payload_path").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => metamethod::payload_ativo().ok_or_else(|| "No active payload found".to_string())?,
    };
    let elf = Elf::open(caminho.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
    let tabela = XrefTable::build(&elf);
    let indice = Indice::novo(&elf);
    let anchors = vm::resolve_com(&elf, &tabela);
    let mut raiz = anchors.to_json();
    if let Some(obj) = raiz.as_object_mut() {
        obj.insert("payload_path".into(), json!(elf.path));
        if let Ok(t) = opcodes::achar_tabelas_luau(&elf) {
            obj.insert("scramble_remap".into(), json!(format!("{:#x}", t.remap)));
            obj.insert("scramble_oplen".into(), json!(format!("{:#x}", t.oplen)));
            obj.insert("scramble_k".into(), json!(t.k));
        }
        if let Some(site) = engine::achar_site_verificacao(&elf, &tabela, &indice) {
            obj.insert("verification_site".into(), json!(format!("{site:#x}")));
        }
    }
    serde_json::to_string_pretty(&raiz).map_err(|e| e.to_string())
}

fn conectar_motor(pid: Option<i32>) -> Result<Motor, String> {
    match pid {
        Some(p) if p > 0 => Motor::conectar_pid(p).map_err(|e| e.to_string()),
        _ => Motor::conectar().map_err(|e| e.to_string()),
    }
}

fn executar_e_capturar(codigo: &str, pid: Option<i32>, timeout_ms: u64) -> Result<Value, String> {
    // Valida sintaxe Luau localmente antes de anexar no processo do jogo.
    if let Err(e) = engine::compilar(codigo) {
        return Ok(json!({
            "pid": pid.unwrap_or(0),
            "timed_out": false,
            "result": {
                "ok": false,
                "logs": [],
                "returned": "",
                "error": format!("compile error: {e}"),
            }
        }));
    }

    let mut motor = match pid {
        Some(p) if p > 0 => {
            if !pid_vivo(p) {
                return Err(format!(
                    "CLIENT NOT RUNNING: pid {p} is closed or crashed."
                ));
            }
            conectar_motor(Some(p))?
        }
        _ => conectar_motor(None)?,
    };
    let log_path = caminho_log_padrao();
    let offset_inicial = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);

    let vigia = motor.anel_ponte().and_then(|anel| {
        match Vigia::iniciar(motor.pid, anel, ponte::atender_padrao) {
            Ok(v) => Some(v),
            Err(ErroPonte::JaAtendido) => None,
            Err(_) => None,
        }
    });

    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let tag = format!("__LMCP_{id}__");

    let timeout_clamped = timeout_ms.clamp(500, 60_000);
    let timeout_secs = (timeout_clamped as f64) / 1000.0;
    let embrulho = format!(
        r##"
local __tag = "{tag}"
local __real_print = print
local __real_warn = warn
local __alive = true
local __co = task.spawn(function()
    local __logs = {{}}
    local function __fmt(...)
        local n = select("#", ...)
        local p = {{}}
        for i = 1, n do p[i] = tostring(select(i, ...)) end
        return table.concat(p, "\t")
    end
    local function __emit(kind, msg)
        if #__logs < 500 then
            __logs[#__logs + 1] = kind .. ": " .. msg
        end
    end
    local __env = getfenv(0)
    local __old_print, __old_warn = __env.print, __env.warn
    __env.print = function(...)
        __emit("PRINT", __fmt(...))
        if __real_print then __real_print(...) end
    end
    __env.warn = function(...)
        __emit("WARN", __fmt(...))
        if __real_warn then __real_warn(...) end
    end
    local __ok, __res = pcall(function()
        return table.pack((function()
{codigo}
        end)())
    end)
    __alive = false
    __env.print = __old_print
    __env.warn = __old_warn
    local __ret_str = ""
    if __ok and type(__res) == "table" and __res.n and __res.n > 0 then
        local parts = {{}}
        for i = 1, __res.n do parts[i] = tostring(__res[i]) end
        __ret_str = table.concat(parts, "\t")
    end
    local __total_len = #__ret_str
    local __truncated = false
    if __total_len > 262144 then
        __ret_str = string.sub(__ret_str, 1, 262144)
        __truncated = true
    end
    local __payload = game:GetService("HttpService"):JSONEncode({{
        ok = __ok,
        logs = __logs,
        returned = __ret_str,
        truncated = __truncated,
        total_len = __total_len,
        error = (not __ok) and tostring(__res) or nil,
    }})
    local __chunk = 700
    local __sent = 0
    for i = 1, #__payload, __chunk do
        __real_print(__tag .. ":C:" .. string.sub(__payload, i, i + __chunk - 1))
        __sent += 1
        if __sent % 16 == 0 then
            task.wait()
        end
    end
    __real_print(__tag .. ":END")
end)
task.delay({timeout_secs:.3}, function()
    if __alive then
        __alive = false
        pcall(task.cancel, __co)
    end
end)
"##,
        tag = tag,
        codigo = codigo,
        timeout_secs = timeout_secs,
    );

    if let Err(e) = motor.executar(&embrulho) {
        if let Some(v) = vigia {
            let _ = v.parar();
        }
        if !pid_vivo(motor.pid) {
            let ev = registrar_evento_morte(motor.pid, &format!("crashed or closed during execution ({e})"));
            return Err(format!(
                "CLIENT CRASHED OR CLOSED: pid {} died during execution ({e}).\nLast log lines:\n{}",
                motor.pid,
                ev["log_tail"].as_str().unwrap_or("")
            ));
        }
        return Err(e.to_string());
    }

    let prazo = Instant::now() + Duration::from_millis(timeout_ms.clamp(500, 60_000));
    let mut chunks = String::new();
    let mut concluido = false;
    let mut pos = offset_inicial;

    while Instant::now() < prazo {
        if !pid_vivo(motor.pid) {
            if let Some(v) = vigia {
                let _ = v.parar();
            }
            let ev = registrar_evento_morte(motor.pid, "crashed or closed while running script");
            return Err(format!(
                "CLIENT CRASHED OR CLOSED: pid {} exited while running script.\nLast log lines:\n{}",
                motor.pid,
                ev["log_tail"].as_str().unwrap_or("")
            ));
        }
        if let Ok(mut f) = fs::File::open(&log_path) {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if len > pos && f.seek(SeekFrom::Start(pos)).is_ok() {
                let mut buf = String::new();
                let _ = f.read_to_string(&mut buf);
                pos = len;
                for line in buf.lines() {
                    if let Some(rest) = line.split_once(&format!("{tag}:C:")).map(|(_, r)| r) {
                        chunks.push_str(rest);
                    }
                    if line.contains(&format!("{tag}:END")) {
                        concluido = true;
                    }
                }
                if concluido {
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if let Some(v) = vigia {
        let _ = v.parar();
    }

    if !concluido {
        return Ok(json!({
            "pid": motor.pid,
            "timed_out": true,
            "partial_output": chunks,
        }));
    }

    let parsed: Value = match serde_json::from_str(&chunks) {
        Ok(v) => v,
        Err(e) => json!({
            "ok": false,
            "error": format!("Malformed/truncated output from client ({e})"),
            "truncated": true,
            "total_len": chunks.len(),
            "logs": [chunks],
        }),
    };
    Ok(json!({
        "pid": motor.pid,
        "timed_out": false,
        "result": parsed,
    }))
}

fn formatar_resultado_limpo(res: &Value) -> Result<String, String> {
    if res.get("timed_out").and_then(|v| v.as_bool()).unwrap_or(false) {
        let pid = res.get("pid").and_then(|v| v.as_i64()).unwrap_or(0);
        let partial = res.get("partial_output").and_then(|v| v.as_str()).unwrap_or("");
        return Err(if partial.is_empty() {
            format!("Execution timed out on pid {pid}")
        } else {
            format!("Execution timed out on pid {pid}; partial output:\n{partial}")
        });
    }

    let r = res.get("result").unwrap_or(res);
    let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
    let mut linhas = Vec::new();
    if let Some(arr) = r.get("logs").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if let Some(rest) = s.strip_prefix("PRINT: ") {
                    linhas.push(rest.to_string());
                } else if let Some(rest) = s.strip_prefix("WARN: ") {
                    linhas.push(format!("[WARN] {rest}"));
                } else {
                    linhas.push(s.to_string());
                }
            }
        }
    }

    if !ok {
        let err = r
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Execution error");
        if linhas.is_empty() {
            return Err(err.to_string());
        }
        return Err(format!("{}\n\nOutput before error:\n{}", err, linhas.join("\n")));
    }

    let truncated = r.get("truncated").and_then(|v| v.as_bool()).unwrap_or(false);
    let total_len = r.get("total_len").and_then(|v| v.as_u64()).unwrap_or(0);

    let returned = r.get("returned").and_then(|v| v.as_str()).unwrap_or("");
    if !returned.is_empty() {
        linhas.push(returned.to_string());
    }
    if truncated {
        linhas.push(format!(
            "-- [output truncated: {} of {} bytes]",
            returned.len(),
            total_len
        ));
    }
    if linhas.is_empty() {
        return Ok("(executed ok, no output)".to_string());
    }
    Ok(linhas.join("\n"))
}

fn lua_long_string(s: &str) -> String {
    let mut eq = String::from("==");
    while s.contains(&format!("]{eq}]")) || s.contains(&format!("[{eq}[")) {
        eq.push('=');
    }
    format!("[{eq}[\n{s}]{eq}]")
}

fn tool_execute_luau(args: &Value) -> Result<String, String> {
    let code = args
        .get("code")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: code".to_string())?;
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);
    let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(5000);
    let res = executar_e_capturar(code, pid, timeout_ms)?;
    formatar_resultado_limpo(&res)
}

fn tool_inspect_game_tree(args: &Value) -> Result<String, String> {
    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("game");
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);
    let max_children = args
        .get("max_children")
        .and_then(|v| v.as_u64())
        .unwrap_or(100)
        .clamp(1, 500);

    let lua = format!(
        r#"
local path = {path_lit}
local cur = game
if path ~= "game" and path ~= "" then
    local parts = string.split(path, ".")
    local i = 1
    if parts[1] == "game" then
        i = 2
    elseif parts[1] == "workspace" or parts[1] == "Workspace" then
        cur = workspace
        i = 2
    end
    while i <= #parts and cur do
        local name = parts[i]
        cur = cur:FindFirstChild(name)
            or (cur == game and (game:FindService(name) or pcall(function() return game:GetService(name) end) and game:GetService(name)))
            or (name == "LocalPlayer" and cur == game:FindService("Players") and cur.LocalPlayer)
        i += 1
    end
end
if not cur then
    error("Instance not found for path: " .. path)
end
local all = cur:GetChildren()
local lines = {{ string.format("Instance: %s | %s (children=%d)", cur.ClassName, cur:GetFullName(), #all) }}
for idx, ch in ipairs(all) do
    if idx > {max_children} then
        lines[#lines + 1] = string.format("  ... (%d more)", #all - {max_children})
        break
    end
    lines[#lines + 1] = string.format("  %s | %s | %s", ch.ClassName, ch.Name, ch:GetFullName())
end
return table.concat(lines, "\n")
"#,
        path_lit = lua_long_string(path),
        max_children = max_children
    );
    let res = executar_e_capturar(&lua, pid, 5000)?;
    formatar_resultado_limpo(&res)
}

fn tool_list_live_scripts(args: &Value) -> Result<String, String> {
    let source = args.get("source").and_then(|v| v.as_str()).unwrap_or("all");
    let filter = args.get("filter").and_then(|v| v.as_str()).unwrap_or("");
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(100)
        .clamp(1, 500);
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);

    let getter = match source {
        "running" => "getrunningscripts",
        "modules" => "getloadedmodules",
        _ => "getscripts",
    };

    let lua = format!(
        r#"
local fn = {getter}
if type(fn) ~= "function" then
    error("{getter} is not available")
end
local filtro = string.lower({filter_lit})
local list = fn()
local lines = {{}}
local matched = 0
for _, s in ipairs(list) do
    local full = s:GetFullName()
    if filtro == "" or string.find(string.lower(full), filtro, 1, true) then
        matched += 1
        if matched <= {limit} then
            lines[#lines + 1] = s.ClassName .. " | " .. full
        end
    end
end
lines[#lines + 1] = string.format("Total: %d matched / %d total", matched, #list)
return table.concat(lines, "\n")
"#,
        getter = getter,
        filter_lit = lua_long_string(filter),
        limit = limit
    );
    let res = executar_e_capturar(&lua, pid, 5000)?;
    formatar_resultado_limpo(&res)
}

fn tool_decompile_script(args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);
    let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(10_000);
    let save_name = args.get("save_to_workspace").and_then(|v| v.as_str());

    let lua = format!(
        r#"
local path = {path_lit}
local function resolver_por_caminho(p)
    local cur = game
    local parts = string.split(p, ".")
    local i = 1
    if parts[1] == "game" then
        i = 2
    elseif parts[1] == "workspace" or parts[1] == "Workspace" then
        cur = workspace
        i = 2
    end
    while i <= #parts and cur do
        local name = parts[i]
        cur = cur:FindFirstChild(name)
            or (cur == game and game:FindService(name))
            or (name == "LocalPlayer" and cur == game:FindService("Players") and cur.LocalPlayer)
        i += 1
    end
    return cur
end

local function coletar_scripts()
    local out = {{}}
    local seen = {{}}
    for _, getter in ipairs({{ getscripts, getrunningscripts, getloadedmodules, getnilinstances }}) do
        if type(getter) == "function" then
            local ok, list = pcall(getter)
            if ok and type(list) == "table" then
                for _, inst in ipairs(list) do
                    if typeof(inst) == "Instance" and not seen[inst] and inst:IsA("LuaSourceContainer") then
                        seen[inst] = true
                        out[#out + 1] = inst
                    end
                end
            end
        end
    end
    return out
end

local cur = resolver_por_caminho(path)
if not cur or not cur:IsA("LuaSourceContainer") then
    local target_low = string.lower(path)
    local target_short = string.gsub(target_low, "^game%.", "")
    local exact, suffix, by_name = {{}}, {{}}, {{}}
    for _, s in ipairs(coletar_scripts()) do
        local full = s:GetFullName()
        local full_low = string.lower(full)
        local name_low = string.lower(s.Name)
        if full_low == target_low or full_low == target_short then
            exact[#exact + 1] = s
        elseif #full_low > #target_short and string.sub(full_low, -(#target_short + 1)) == ("." .. target_short) then
            suffix[#suffix + 1] = s
        elseif name_low == target_low then
            by_name[#by_name + 1] = s
        end
    end
    local matches = (#exact > 0 and exact) or (#suffix > 0 and suffix) or by_name
    if #matches == 1 then
        cur = matches[1]
    elseif #matches > 1 then
        local nomes = {{}}
        for idx, m in ipairs(matches) do
            if idx > 20 then break end
            nomes[#nomes + 1] = "  - " .. m.ClassName .. " | " .. m:GetFullName()
        end
        error("Multiple scripts matched '" .. path .. "':\n" .. table.concat(nomes, "\n"))
    else
        error("Script not found: " .. path)
    end
end

local header = string.format("-- Script: %s (%s)", cur:GetFullName(), cur.ClassName)
local bc
if type(getscriptbytecode) == "function" then
    local okb, res_bc = pcall(getscriptbytecode, cur)
    if okb and type(res_bc) == "string" and #res_bc > 0 then
        bc = res_bc
    end
end
if not bc then
    return header .. "\n-- Script has no readable or stripped bytecode; skipping decompile/getscriptclosure."
end

if type(decompile) == "function" then
    local ok, src = pcall(decompile, cur)
    if ok and type(src) == "string" and #src > 0 then
        return header .. "\n\n" .. src
    end
end

local info = {{ header, "-- Decompiler unavailable; bytecode/proto summary:" }}
if type(getscripthash) == "function" then
    local okh, h = pcall(getscripthash, cur)
    if okh and h then info[#info + 1] = "-- Hash: " .. tostring(h) end
end
info[#info + 1] = "-- Bytecode bytes: " .. tostring(#bc)
if type(getscriptclosure) == "function" and type(debug) == "table" then
    local okc, cl = pcall(getscriptclosure, cur)
    if okc and type(cl) == "function" then
        if type(debug.getconstants) == "function" then
            local okk, consts = pcall(debug.getconstants, cl)
            if okk and type(consts) == "table" then
                info[#info + 1] = "-- Constants (" .. #consts .. "):"
                for idx, val in ipairs(consts) do
                    if idx > 80 then break end
                    info[#info + 1] = string.format("--   [%d] (%s) %s", idx, typeof(val), tostring(val))
                end
            end
        end
        if type(debug.getprotos) == "function" then
            local okp, protos = pcall(debug.getprotos, cl)
            if okp and type(protos) == "table" then
                info[#info + 1] = "-- Sub-protos: " .. #protos
            end
        end
    end
end
return table.concat(info, "\n")
"#,
        path_lit = lua_long_string(path)
    );

    let res = executar_e_capturar(&lua, pid, timeout_ms)?;
    let mut texto = formatar_resultado_limpo(&res)?;
    if texto.trim().is_empty() || texto == "(executed ok, no output)" {
        return Err("decompile_script: empty output (reason: empty)".to_string());
    }
    if let Some(rel) = save_name {
        let raiz = arquivos::raiz_padrao();
        fs::create_dir_all(&raiz)
            .map_err(|e| format!("decompile_script: failed to create workspace root: {e}"))?;
        let dest = arquivos::resolver(&raiz, rel)
            .ok_or_else(|| format!("decompile_script: invalid save_to_workspace path: {rel}"))?;
        if let Some(pai) = dest.parent() {
            fs::create_dir_all(pai)
                .map_err(|e| format!("decompile_script: failed to create parent dir: {e}"))?;
        }
        fs::write(&dest, texto.as_bytes())
            .map_err(|e| format!("decompile_script: failed to write {}: {e}", dest.display()))?;
        texto.push_str(&format!("\n-- Saved to: {} ({} bytes)", dest.display(), texto.len()));
    }
    Ok(texto)
}

fn resolver_instancia_lua(path_lit: &str) -> String {
    format!(
        r#"
local path = {path_lit}
local cur = game
if path ~= "game" and path ~= "" then
    local parts = string.split(path, ".")
    local i = 1
    if parts[1] == "game" then
        i = 2
    elseif parts[1] == "workspace" or parts[1] == "Workspace" then
        cur = workspace
        i = 2
    end
    while i <= #parts and cur do
        local name = parts[i]
        cur = cur:FindFirstChild(name)
            or (cur == game and (game:FindService(name) or pcall(function() return game:GetService(name) end) and game:GetService(name)))
            or (name == "LocalPlayer" and cur == game:FindService("Players") and cur.LocalPlayer)
        i += 1
    end
end
if not cur then
    error("Instance not found for path: " .. path)
end
"#
    )
}

fn tool_delete_workspace_file(args: &Value) -> Result<String, String> {
    let rel = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let raiz = raiz_para(args.get("root").and_then(|v| v.as_str()))?;
    let destino = arquivos::resolver(&raiz, rel)
        .ok_or_else(|| format!("Invalid relative path: {rel}"))?;
    if !destino.is_file() {
        return Err(format!("File not found: {}", destino.display()));
    }
    fs::remove_file(&destino).map_err(|e| format!("Failed to delete {}: {e}", destino.display()))?;
    Ok(format!("Deleted {}", destino.display()))
}

fn tool_run_workspace_script(args: &Value) -> Result<String, String> {
    let rel = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let raiz = raiz_para(args.get("root").and_then(|v| v.as_str()))?;
    let destino = arquivos::resolver(&raiz, rel)
        .ok_or_else(|| format!("Invalid relative path: {rel}"))?;
    let codigo = fs::read_to_string(&destino)
        .map_err(|e| format!("Failed to read {}: {e}", destino.display()))?;
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);
    let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(5000);
    let res = executar_e_capturar(&codigo, pid, timeout_ms)?;
    formatar_resultado_limpo(&res)
}

fn tool_get_game_state(args: &Value) -> Result<String, String> {
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);
    let mut rastreador = metamethod::estado_jogo::RastreadorJogo::default();
    let log_path = rastreador.caminho_cacheado();
    let _ = rastreador.atualizar(&log_path);

    let lua = r#"
local lp = game:GetService("Players").LocalPlayer
local pos = "none"
if lp and lp.Character then
    local hrp = lp.Character:FindFirstChild("HumanoidRootPart") or lp.Character.PrimaryPart
    if hrp then
        local p = hrp.Position
        pos = string.format("(%.2f, %.2f, %.2f)", p.X, p.Y, p.Z)
    end
end
return string.format(
    "PlaceId=%s\nGameId=%s\nJobId=%s\nPlayer=%s (UserId=%s, DisplayName=%s)\nCharacterPos=%s",
    tostring(game.PlaceId),
    tostring(game.GameId),
    tostring(game.JobId),
    lp and lp.Name or "nil",
    lp and tostring(lp.UserId) or "nil",
    lp and lp.DisplayName or "nil",
    pos
)
"#;
    let res = executar_e_capturar(lua, pid, 5000)?;
    let out = formatar_resultado_limpo(&res)?;
    Ok(format!(
        "{out}\nLogTracker: em_jogo={}, em_transicao={}, log={}",
        rastreador.em_jogo(),
        rastreador.em_transicao(),
        log_path.display()
    ))
}

fn tool_search_instances(args: &Value) -> Result<String, String> {
    let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let class_name = args.get("class_name").and_then(|v| v.as_str()).unwrap_or("");
    let root_path = args.get("root_path").and_then(|v| v.as_str()).unwrap_or("game");
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(100)
        .clamp(1, 500);
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);

    let resolver = resolver_instancia_lua(&lua_long_string(root_path));
    let lua = format!(
        r#"{resolver}
local q = string.lower({query_lit})
local cls = {class_lit}
local hits = {{}}
for _, v in ipairs(cur:GetDescendants()) do
    local ok_cls = (cls == "") or v:IsA(cls)
    if ok_cls then
        local full = v:GetFullName()
        if q == "" or string.find(string.lower(v.Name), q, 1, true) or string.find(string.lower(full), q, 1, true) then
            hits[#hits + 1] = string.format("%s | %s", v.ClassName, full)
            if #hits >= {limit} then break end
        end
    end
end
return string.format("Matches (%d):\n%s", #hits, table.concat(hits, "\n"))
"#,
        query_lit = lua_long_string(query),
        class_lit = lua_long_string(class_name),
        limit = limit
    );
    let res = executar_e_capturar(&lua, pid, 8000)?;
    formatar_resultado_limpo(&res)
}

fn tool_get_instance_properties(args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);

    let resolver = resolver_instancia_lua(&lua_long_string(path));
    let lua = format!(
        r#"{resolver}
local lines = {{
    "ClassName: " .. cur.ClassName,
    "FullName: " .. cur:GetFullName(),
    "Parent: " .. (cur.Parent and cur.Parent:GetFullName() or "nil"),
}}
local props = {{
    "Value", "Text", "PlaceholderText", "Visible", "Enabled", "Active",
    "Position", "Size", "CFrame", "Anchored", "CanCollide", "Transparency",
    "Color", "MaxActivationDistance", "ActionText", "ObjectText", "HoldDuration",
}}
for _, p in ipairs(props) do
    local ok, val = pcall(function() return cur[p] end)
    if ok and val ~= nil then
        lines[#lines + 1] = string.format("%s = %s (%s)", p, tostring(val), typeof(val))
    end
end
local ok_a, attrs = pcall(function() return cur:GetAttributes() end)
if ok_a and type(attrs) == "table" then
    local a_lines = {{}}
    for k, v in pairs(attrs) do
        a_lines[#a_lines + 1] = string.format("  %s = %s (%s)", tostring(k), tostring(v), typeof(v))
    end
    if #a_lines > 0 then
        lines[#lines + 1] = "Attributes:"
        for _, l in ipairs(a_lines) do lines[#lines + 1] = l end
    end
end
local ok_t, tags = pcall(function() return cur:GetTags() end)
if ok_t and type(tags) == "table" and #tags > 0 then
    lines[#lines + 1] = "Tags: " .. table.concat(tags, ", ")
end
return table.concat(lines, "\n")
"#
    );
    let res = executar_e_capturar(&lua, pid, 5000)?;
    formatar_resultado_limpo(&res)
}

fn tool_get_script_strings(args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let filter = args.get("filter").and_then(|v| v.as_str()).unwrap_or("");
    let min_len = args.get("min_len").and_then(|v| v.as_u64()).unwrap_or(4).clamp(1, 100);
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(200).clamp(1, 1000);
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);

    let resolver = resolver_instancia_lua(&lua_long_string(path));
    let lua = format!(
        r#"{resolver}
if not cur:IsA("LuaSourceContainer") then
    error("Instance is not a script: " .. cur.ClassName)
end
local bc = type(getscriptbytecode) == "function" and select(2, pcall(getscriptbytecode, cur)) or nil
local q = string.lower({filter_lit})
local seen = {{}}
local out = {{}}
local function push(s)
    if #s < {min_len} or seen[s] then return end
    if q ~= "" and not string.find(string.lower(s), q, 1, true) then return end
    seen[s] = true
    out[#out + 1] = s
end
if type(bc) == "string" and #bc > 0 then
    local pat = string.rep("[%w_%.%:%/%-% %(%)]", {min_len}) .. "+"
    for s in string.gmatch(bc, pat) do
        push(s)
        if #out >= {limit} then break end
    end
elseif type(getscriptclosure) == "function" and type(debug) == "table" and type(debug.getconstants) == "function" then
    local okc, cl = pcall(getscriptclosure, cur)
    if okc and type(cl) == "function" then
        local okk, consts = pcall(debug.getconstants, cl)
        if okk and type(consts) == "table" then
            for _, v in ipairs(consts) do
                if type(v) == "string" then
                    push(v)
                    if #out >= {limit} then break end
                end
            end
        end
    end
else
    error("No readable bytecode or constants for script: " .. cur:GetFullName())
end
return string.format("Strings from %s (%d):\n%s", cur:GetFullName(), #out, table.concat(out, "\n"))
"#,
        filter_lit = lua_long_string(filter),
        min_len = min_len,
        limit = limit
    );
    let res = executar_e_capturar(&lua, pid, 8000)?;
    formatar_resultado_limpo(&res)
}

fn tool_search_gc(args: &Value) -> Result<String, String> {
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: key".to_string())?;
    let value_type = args.get("value_type").and_then(|v| v.as_str()).unwrap_or("");
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(25).clamp(1, 100);
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);

    let lua = format!(
        r#"
if type(getgc) ~= "function" then
    error("getgc is not available")
end
local key = {key_lit}
local vtype = {vtype_lit}
local hits = {{}}
local objs = getgc(true)
for _, o in ipairs(objs) do
    if type(o) == "table" then
        local ok, val = pcall(rawget, o, key)
        if ok and val ~= nil then
            local vt = typeof(val)
            if vtype == "" or vt == vtype or type(val) == vtype then
                local keys = {{}}
                local n = 0
                for k, kv in pairs(o) do
                    n += 1
                    if #keys < 12 then
                        keys[#keys + 1] = tostring(k) .. ":" .. typeof(kv)
                    end
                end
                hits[#hits + 1] = string.format("[%d] %s=%s (%s) | total_keys=%d | sample=[%s]",
                    #hits + 1, key, tostring(val), vt, n, table.concat(keys, ", "))
                if #hits >= {limit} then break end
            end
        end
    end
end
return string.format("GC matches for '%s' (%d):\n%s", key, #hits, table.concat(hits, "\n"))
"#,
        key_lit = lua_long_string(key),
        vtype_lit = lua_long_string(value_type),
        limit = limit
    );
    let res = executar_e_capturar(&lua, pid, 8000)?;
    formatar_resultado_limpo(&res)
}

fn tool_save_model(args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required argument: path".to_string())?;
    let file_name = args.get("file_name").and_then(|v| v.as_str()).unwrap_or("");
    let binary = args.get("binary").and_then(|v| v.as_bool()).unwrap_or(true);
    let decompile = args.get("decompile").and_then(|v| v.as_bool()).unwrap_or(true);
    let nil_instances = args
        .get("nil_instances")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let pid = args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32);
    let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(30_000);

    let resolver = resolver_instancia_lua(&lua_long_string(path));
    let lua = format!(
        r#"{resolver}
local SOURCE = "https://pastebin.com/raw/E8tYKemm"
local function polishName(rawName)
    local name = tostring(rawName or "Model")
        :gsub('[<>:"/\\|?*]', "_")
        :gsub("[%c]", "")
        :gsub("^%s+", "")
        :gsub("%s+$", "")
    if name == "" then name = "Model" end
    return name
end

local core = rawget(_G, "__LUARIA_DEX_SERIALIZER")
if type(core) ~= "table" or type(core.Save) ~= "function" then
    local ok_get, scroll = pcall(function() return game:HttpGet(SOURCE, true) end)
    if not ok_get or type(scroll) ~= "string" or scroll == "" then
        error("Failed to download DexSerializer: " .. tostring(scroll))
    end
    local blueprint, failure = loadstring(scroll, "DexSerializer")
    if not blueprint then
        error("Failed to compile DexSerializer: " .. tostring(failure))
    end
    local ok_exec, loaded = pcall(blueprint)
    if not ok_exec or type(loaded) ~= "table" or type(loaded.Init) ~= "function" or type(loaded.Save) ~= "function" then
        error("Failed to execute DexSerializer: " .. tostring(loaded))
    end
    local ok_init, initialized, reason = pcall(loaded.Init)
    if not ok_init or not initialized then
        error("DexSerializer Init failed: " .. tostring(reason or initialized))
    end
    core = loaded
    _G.__LUARIA_DEX_SERIALIZER = core
end

local raw_name = {file_name_lit}
local title = polishName(raw_name ~= "" and raw_name or cur.Name)
title = title:gsub("%.rbxm[x]?$", "")

local recipe = {{
    Binary = {binary},
    Decompile = {decompile},
    DecompileTimeout = 15,
    MaxThreads = 3,
    NilInstances = {nil_instances},
    ShowStatus = false,
    SavePlayers = false,
    RemovePlayerCharacters = false,
    SavePlayerCharacters = false,
    IsolateStarterPlayer = false,
    IgnoreDefaultProps = true,
    IgnoreNotArchivable = true,
    SafeMode = false,
    BoostFPS = false,
    AntiIdle = false,
}}

local ok_save, result, reason = pcall(core.Save, cur, title, recipe)
if not ok_save then
    error("save_model failed: " .. tostring(result))
end
if result == false then
    error("save_model rejected: " .. tostring(reason))
end
local ext = {binary} and ".rbxm" or ".rbxmx"
return string.format("Saved %s (%s) -> Workspace/%s%s", cur:GetFullName(), cur.ClassName, title, ext)
"#,
        file_name_lit = lua_long_string(file_name),
        binary = binary,
        decompile = decompile,
        nil_instances = nil_instances,
    );

    let res = executar_e_capturar(&lua, pid, timeout_ms)?;
    formatar_resultado_limpo(&res)
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn initialize_e_tools_list_respondem_valido() {
        let init = processar_mensagem(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        )
        .expect("initialize responde");
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "metamethod-mcp");

        let notif = processar_mensagem(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        );
        assert!(notif.is_none());

        let list = processar_mensagem(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .expect("tools/list responde");
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.len() >= 18);
        let nomes: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for esperado in [
            "list_workspace",
            "read_workspace_file",
            "write_workspace_file",
            "delete_workspace_file",
            "run_workspace_script",
            "decompile_script",
            "execute_luau",
            "get_game_state",
            "search_instances",
            "get_instance_properties",
            "get_script_strings",
            "search_gc",
            "save_model",
        ] {
            assert!(nomes.contains(&esperado), "missing tool: {esperado}");
        }
    }

    #[test]
    fn delete_workspace_file_rejeita_caminho_invalido() {
        let err = tool_delete_workspace_file(&json!({ "path": "../fora.txt" })).unwrap_err();
        assert!(err.contains("Invalid relative path"));
    }

    #[test]
    fn lua_long_string_escapa_colchetes_aninhados() {
        let s = "local a = [==[oi]==] .. [[x]]";
        let lit = lua_long_string(s);
        assert!(lit.starts_with("[===["));
        assert!(lit.ends_with("]===]"));
    }

    #[test]
    fn formatar_resultado_limpo_omite_logs_internos() {
        let ok_res = json!({
            "pid": 123,
            "timed_out": false,
            "result": {
                "ok": true,
                "logs": ["PRINT: oi", "WARN: cuidado"],
                "returned": "-- Script: game.Test\nreturn 1"
            }
        });
        let texto = formatar_resultado_limpo(&ok_res).unwrap();
        assert_eq!(texto, "oi\n[WARN] cuidado\n-- Script: game.Test\nreturn 1");

        let only_ret = json!({
            "pid": 123,
            "timed_out": false,
            "result": {
                "ok": true,
                "logs": [],
                "returned": "local x = 1"
            }
        });
        assert_eq!(formatar_resultado_limpo(&only_ret).unwrap(), "local x = 1");

        let err_res = json!({
            "pid": 123,
            "timed_out": false,
            "result": {
                "ok": false,
                "logs": [],
                "error": "Script not found: Foo"
            }
        });
        assert_eq!(formatar_resultado_limpo(&err_res).unwrap_err(), "Script not found: Foo");
    }

    #[test]
    fn registra_evento_de_morte_e_expoe_via_get_client_events() {
        let _ = registrar_evento_morte(999999, "crashed during execution");
        let resp = tool_get_client_events(&json!({ "clear": true })).unwrap();
        let parsed: Value = serde_json::from_str(&resp).unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e["pid"] == 999999 && e["event"] == "client_crashed"));
        assert!(!pid_vivo(999999));
    }
}
