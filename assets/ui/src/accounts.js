// Aba Accounts: Account Manager, Headless client, Disable 3D, Anti-AFK e Auto-Rejoin.

import { $, api, escapar, icone, postar } from "./util.js";
import { estado } from "./estado.js";
import { toast } from "./dialogo.js";

const POLL_MS = 4000;
let timer = 0;
let carregando = false;
let dados = { config: {}, contas: [], clientes: [] };

async function atualizar() {
  if (carregando) return;
  carregando = true;
  clearTimeout(timer);
  try {
    const res = await api("/api/contas");
    if (res && res.ok) {
      dados = res;
      renderizar();
    }
  } catch (e) {
    // Silencioso no polling em background
  } finally {
    carregando = false;
    if (!document.hidden) {
      timer = setTimeout(atualizar, POLL_MS);
    }
  }
}

async function enviar(rota, corpo) {
  const res = await postar(rota, corpo);
  if (!res.ok) throw new Error(res.erro || "request failed");
  return res;
}

function renderizarConfig() {
  const cfg = dados.config || {};
  $("#acc-opt-headless").checked = !!cfg.headless;
  $("#acc-opt-disable3d").checked = !!cfg.disable_3d;
  $("#acc-opt-antiafk").checked = cfg.anti_afk !== false;
  $("#acc-opt-autorejoin").checked = cfg.auto_rejoin !== false;
  const placeInput = $("#acc-default-place");
  if (document.activeElement !== placeInput) {
    placeInput.value = cfg.default_place || "";
  }
}

function htmlAvatar(userId) {
  const img = userId
    ? `<img loading="lazy" alt="" src="/api/headshot?uid=${escapar(userId)}" />`
    : "";
  return `<span class="acc-avatar">${icone("i-usuario")}${img}</span>`;
}

function renderizarContas() {
  const lista = $("#acc-lista-contas");
  const contas = dados.contas || [];
  if (!contas.length) {
    lista.innerHTML = `<p class="acc-vazio">No saved accounts yet. Import your current Mocktail session or paste a .ROBLOSECURITY cookie above.</p>`;
    return;
  }
  lista.innerHTML = contas
    .map((acc) => {
      const vivo = acc.running_pid != null;
      const nome = acc.display_name || acc.username || acc.label;
      const login = acc.username ? ` (@${acc.username})` : "";
      const place = acc.last_place_id || acc.place_id || "—";
      return `<li class="acc-item" data-acc="${escapar(acc.id)}">
        <div class="acc-ident">
          ${htmlAvatar(acc.user_id)}
          <div>
            <div class="acc-nome">${escapar(nome)}${escapar(login)}</div>
            <div class="acc-meta">UserId ${escapar(acc.user_id ?? "—")} · Place ${escapar(place)}${vivo ? ` · PID ${escapar(acc.running_pid)}` : ""}</div>
            <div class="acc-badges">
              <span class="acc-badge ${vivo ? "ok" : ""}">${vivo ? "Running" : "Offline"}</span>
              ${acc.headless === true ? '<span class="acc-badge">Headless</span>' : ""}
              ${acc.auto_rejoin === false ? '<span class="acc-badge warn">No Rejoin</span>' : ""}
            </div>
          </div>
        </div>
        <div class="acc-acoes">
          <input class="acc-input" style="max-width:165px" type="text" data-acc-place="${escapar(acc.id)}" value="${escapar(acc.place_id || "")}" placeholder="PlaceId / Link" />
          ${
            vivo
              ? `<button type="button" class="btn" data-acc-acao="parar" data-id="${escapar(acc.id)}">Stop</button>`
              : `<button type="button" class="btn btn-primario" data-acc-acao="lancar" data-id="${escapar(acc.id)}">Launch</button>`
          }
          <button type="button" class="btn btn-fantasma" data-acc-acao="remover" data-id="${escapar(acc.id)}">Remove</button>
        </div>
      </li>`;
    })
    .join("");
}

function renderizarClientes() {
  const lista = $("#acc-lista-clientes");
  const clientes = dados.clientes || [];
  if (!clientes.length) {
    lista.innerHTML = `<p class="acc-vazio">No active Roblox clients detected.</p>`;
    return;
  }
  lista.innerHTML = clientes
    .map((c) => {
      const nome = c.display || c.nome || `PID ${c.pid}`;
      return `<li class="acc-item">
        <div class="acc-ident">
          ${htmlAvatar(c.user_id)}
          <div>
            <div class="acc-nome">${escapar(nome)}</div>
            <div class="acc-meta">PID ${escapar(c.pid)} · UserId ${escapar(c.user_id ?? "—")} · PlaceId ${escapar(c.place_id ?? "—")}</div>
            <div class="acc-badges">
              <span class="acc-badge ${c.anexado ? "ok" : ""}">${c.anexado ? "Attached" : "Not attached"}</span>
              ${c.anti_afk ? '<span class="acc-badge ok">Anti-AFK</span>' : ""}
              ${c.disable_3d ? '<span class="acc-badge warn">3D Off</span>' : ""}
            </div>
          </div>
        </div>
        <div class="acc-acoes">
          ${
            !c.anexado
              ? `<button type="button" class="btn" data-cli-acao="anexar" data-pid="${escapar(c.pid)}">Attach</button>`
              : ""
          }
          <button type="button" class="btn" data-cli-acao="${c.disable_3d ? "enable_3d" : "disable_3d"}" data-pid="${escapar(c.pid)}">${c.disable_3d ? "Enable 3D" : "Disable 3D"}</button>
          <button type="button" class="btn" data-cli-acao="anti_afk" data-pid="${escapar(c.pid)}">Anti-AFK</button>
          <button type="button" class="btn" data-cli-acao="rejoin" data-pid="${escapar(c.pid)}">Rejoin</button>
          <button type="button" class="btn btn-fantasma" data-cli-acao="kill" data-pid="${escapar(c.pid)}">Kill</button>
        </div>
      </li>`;
    })
    .join("");
}

function renderizar() {
  renderizarConfig();
  renderizarContas();
  renderizarClientes();
}

async function salvarConfigParcial(patch) {
  try {
    await enviar("/api/contas/config", patch);
    await atualizar();
  } catch (e) {
    toast(`config error: ${e.message}`, "erro");
  }
}

export function ligarAccounts() {
  if (!$("#acc-opt-headless")) return;

  $("#acc-opt-headless").addEventListener("change", (e) =>
    salvarConfigParcial({ headless: e.target.checked }),
  );
  $("#acc-opt-disable3d").addEventListener("change", (e) =>
    salvarConfigParcial({ disable_3d: e.target.checked }),
  );
  $("#acc-opt-antiafk").addEventListener("change", (e) =>
    salvarConfigParcial({ anti_afk: e.target.checked }),
  );
  $("#acc-opt-autorejoin").addEventListener("change", (e) =>
    salvarConfigParcial({ auto_rejoin: e.target.checked }),
  );
  $("#btn-acc-save-place").addEventListener("click", () => {
    salvarConfigParcial({ default_place: $("#acc-default-place").value.trim() });
    toast("default place saved", "ok");
  });

  $("#btn-acc-import").addEventListener("click", async () => {
    try {
      await enviar("/api/contas/adicionar", { importar_atual: true });
      toast("imported current Mocktail account", "ok");
      await atualizar();
    } catch (e) {
      toast(e.message, "erro");
    }
  });

  $("#btn-acc-add").addEventListener("click", async () => {
    const cookie = $("#acc-new-cookie").value.trim();
    const label = $("#acc-new-label").value.trim();
    const place_id = $("#acc-new-place").value.trim();
    if (!cookie) {
      toast("paste a .ROBLOSECURITY cookie first", "erro");
      return;
    }
    try {
      await enviar("/api/contas/adicionar", { cookie, label, place_id });
      $("#acc-new-cookie").value = "";
      $("#acc-new-label").value = "";
      $("#acc-new-place").value = "";
      toast("account saved", "ok");
      await atualizar();
    } catch (e) {
      toast(e.message, "erro");
    }
  });

  $("#btn-acc-launch-all").addEventListener("click", async () => {
    try {
      const res = await enviar("/api/contas/lancar", {});
      toast(`launched ${res.launched} account(s)`, "ok");
      await atualizar();
    } catch (e) {
      toast(e.message, "erro");
    }
  });

  $("#btn-acc-stop-all").addEventListener("click", async () => {
    try {
      await enviar("/api/contas/parar", {});
      toast("stopped all managed clients", "ok");
      await atualizar();
    } catch (e) {
      toast(e.message, "erro");
    }
  });

  $("#acc-lista-contas").addEventListener("change", async (e) => {
    const inp = e.target.closest("[data-acc-place]");
    if (!inp) return;
    try {
      await enviar("/api/contas/atualizar", {
        id: inp.dataset.accPlace,
        place_id: inp.value.trim(),
      });
      toast("account place updated", "ok");
    } catch (err) {
      toast(err.message, "erro");
    }
  });

  $("#acc-lista-contas").addEventListener("click", async (e) => {
    const btn = e.target.closest("[data-acc-acao]");
    if (!btn) return;
    const { accAcao, id } = btn.dataset;
    btn.disabled = true;
    try {
      await enviar(`/api/contas/${accAcao}`, { id });
      toast(`account: ${accAcao} ok`, "ok");
      await atualizar();
    } catch (err) {
      toast(err.message, "erro");
    } finally {
      btn.disabled = false;
    }
  });

  $("#acc-lista-clientes").addEventListener("click", async (e) => {
    const btn = e.target.closest("[data-cli-acao]");
    if (!btn) return;
    const pid = Number(btn.dataset.pid);
    const acao = btn.dataset.cliAcao;
    btn.disabled = true;
    try {
      if (acao === "anexar") {
        await enviar("/api/clientes/anexar", { pid });
      } else {
        await enviar("/api/contas/acao_cliente", { pid, acao });
      }
      toast(`${acao} ok on pid ${pid}`, "ok");
      await atualizar();
    } catch (err) {
      toast(err.message, "erro");
    } finally {
      btn.disabled = false;
    }
  });

  document.addEventListener("visibilitychange", () => {
    if (!document.hidden && estado.vista === "accounts") atualizar();
  });

  atualizar();
}
