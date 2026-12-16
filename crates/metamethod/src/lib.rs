pub mod arquivos;
pub mod caps;
pub mod clientes;
pub mod conexao;
pub mod eh_frame;
pub mod estado_jogo;
pub mod sonda;
pub mod engine;
pub mod nativas;
pub mod elf;
pub mod hook;
pub mod luau;
pub mod mailbox;
pub mod mcp_config;
pub mod opcodes;
pub mod plt;
pub mod ponte;
pub mod ponte_codec;
pub mod ponte_layout;
pub mod ponte_nativas;
pub mod prelude;
pub mod process;
pub mod rbxlx;
pub mod remote;
pub mod remoto;
pub mod scan;
pub mod vm;
pub mod violacoes;
pub mod ws;
pub mod xref;

pub use elf::Elf;
pub use vm::Anchors;

/// Descobre o payload ativo. Primeiro tenta o Tipsy (`runtime-generations/active.json`)
/// e depois cai para o `current.json` do Mocktail (Flatpak e nativo).
pub fn payload_ativo() -> Option<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var("HOME").ok()?);
    let xdg = std::env::var("XDG_DATA_HOME").ok().map(std::path::PathBuf::from);

    let mut tipsy_bases = Vec::new();
    if let Some(ref x) = xdg {
        tipsy_bases.push(x.join("tipsy/runtime-generations"));
    }
    tipsy_bases.push(home.join(".local/share/tipsy/runtime-generations"));
    for base in tipsy_bases {
        let Ok(txt) = std::fs::read_to_string(base.join("active.json")) else {
            continue;
        };
        let Ok(j) = serde_json::from_str::<serde_json::Value>(&txt) else {
            continue;
        };
        let Some(gen) = j.get("generation").and_then(|v| v.as_str()) else {
            continue;
        };
        let so = base.join("generations").join(gen).join("lib/x86_64/libroblox.so");
        if so.exists() {
            return Some(so);
        }
    }

    let mut bases = vec![home.join(".var/app/space.bigrat.mocktail/data/mocktail")];
    if let Some(x) = xdg {
        bases.push(x.join("mocktail"));
    }
    bases.push(home.join(".local/share/mocktail"));
    for base in bases {
        let Ok(txt) = std::fs::read_to_string(base.join("current.json")) else {
            continue;
        };
        let Ok(j) = serde_json::from_str::<serde_json::Value>(&txt) else {
            continue;
        };
        let Some(rel) = j.get("payload_path").and_then(|v| v.as_str()) else {
            continue;
        };
        let so = base.join(rel).join("libroblox.so");
        if so.exists() {
            return Some(so);
        }
    }

    if let Ok(so_sober) = crate::process::extrair_elf_sober() {
        return Some(std::path::PathBuf::from(so_sober));
    }
    let cordial_cache = home.join(".cache/cordial/lib/x86_64/libroblox.so");
    if cordial_cache.exists() {
        return Some(cordial_cache);
    }
    if let Ok(builds) = std::fs::read_dir(home.join(".local/share/cordial/builds")) {
        for b in builds.flatten() {
            let so = b.path().join("libroblox.so");
            if so.exists() {
                return Some(so);
            }
        }
    }
    None
}
