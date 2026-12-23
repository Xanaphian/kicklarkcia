import { getClips, getRecordings, getStatus, prepareClipFile } from "./api.js";
import { createClipsView } from "./clips.js";
import { createEditorView } from "./editor.js";
import { el, formatStepName, formatStreamDate } from "./format.js";
import { createIcon } from "./icons.js";
import { createRecordingsView } from "./recordings.js";
import { createSettingsView } from "./settings.js";

const mainEl = document.getElementById("app-main");
const bannerStack = document.getElementById("banner-stack");
const statusPill = document.getElementById("status-pill");
const statusText = document.getElementById("status-text");
const toastRegion = document.getElementById("toast-region");

const state = {
  connected: false,
  reconnecting: false,
  status: null,
  recordings: [],
  clips: [],
  settings: null,
  loadingClips: true,
  loadingRecordings: true,
  clipsError: null,
  recordingsError: null,
  clipFilterRecordingId: null,
  clipSortMode: "score",
  clipOrder: [],
};

let activeView = null;
let currentHash = "";
let eventSource = null;
let reconnectTimer = null;

// Inject inline SVG icons into mobile bottom navigation
document.querySelectorAll(".bottomnav-icon[data-icon]").forEach((slot) => {
  slot.replaceChildren(createIcon(slot.dataset.icon));
});

const ctx = {
  state,
  navigate(targetHash, force = false) {
    if (!force && activeView && activeView.hasUnsavedChanges && activeView.hasUnsavedChanges()) {
      const ok = window.confirm(
        "Kaydedilmemiş değişiklikler var. Sayfadan çıkmak istiyor musunuz?"
      );
      if (!ok) return;
    }
    if (window.location.hash === targetHash) {
      renderRoute();
    } else {
      window.location.hash = targetHash;
    }
  },
  toast(message, isError = false) {
    const item = el("div", isError ? "toast is-error" : "toast", message);
    toastRegion.appendChild(item);
    setTimeout(() => {
      item.remove();
    }, isError ? 5200 : 3200);
  },
  /** Click handler for "Klibi indir" links; does nothing special unless the server is low on disk. */
  async downloadClip(e, clip) {
    if (!state.status || !state.status.low_disk) return;
    e.preventDefault();
    const link = e.currentTarget;
    const href = link.getAttribute("href");
    if (!href || link.dataset.busy) return;
    link.dataset.busy = "1";
    ctx.toast("Klip hazırlanıyor, birazdan inecek.");
    try {
      await prepareClipFile(clip.id);
      const a = document.createElement("a");
      a.href = href;
      a.download = "";
      a.click();
    } catch (err) {
      ctx.toast(err.message || "Klip hazırlanamadı.", true);
    } finally {
      delete link.dataset.busy;
    }
  },
  refreshAll,
  refreshRecordings,
  refreshClips,
  refreshStatus,
};

function parseRoute(hash) {
  const clean = (hash || "").replace(/^#/, "");
  const clipMatch = clean.match(/^\/klip\/(\d+)$/);
  if (clipMatch) {
    return { name: "klip", clipId: Number(clipMatch[1]) };
  }
  if (clean === "/yayinlar") return { name: "yayinlar" };
  if (clean === "/ayarlar") return { name: "ayarlar" };
  return { name: "klipler" };
}

function updateNavHighlight(routeName) {
  const navKey = routeName === "klip" ? "klipler" : routeName;
  document.querySelectorAll("[data-nav]").forEach((link) => {
    link.classList.toggle("is-active", link.dataset.nav === navKey);
  });
}

const scrollPositions = new Map();

function renderRoute() {
  const nextHash = window.location.hash || "#/klipler";
  if (
    currentHash &&
    currentHash !== nextHash &&
    activeView &&
    activeView.hasUnsavedChanges &&
    activeView.hasUnsavedChanges()
  ) {
    const ok = window.confirm(
      "Kaydedilmemiş değişiklikler var. Sayfadan çıkmak istiyor musunuz?"
    );
    if (!ok) {
      window.history.replaceState(null, "", currentHash);
      return;
    }
  }

  scrollPositions.set(currentHash, window.scrollY);
  currentHash = nextHash;
  const route = parseRoute(nextHash);
  updateNavHighlight(route.name);

  if (activeView && activeView.destroy) {
    activeView.destroy();
  }
  activeView = null;
  mainEl.replaceChildren();
  mainEl.classList.toggle("is-editor", route.name === "klip");

  if (route.name === "klip") {
    activeView = createEditorView(ctx, route.clipId);
  } else if (route.name === "yayinlar") {
    activeView = createRecordingsView(ctx);
  } else if (route.name === "ayarlar") {
    activeView = createSettingsView(ctx);
  } else {
    activeView = createClipsView(ctx);
  }

  mainEl.appendChild(activeView.el);
  // Returning to the clip grid keeps the place; every other page starts at the top.
  const keep = route.name === "klipler" ? scrollPositions.get(nextHash) || 0 : 0;
  window.scrollTo(0, keep);
}

function renderBanners() {
  bannerStack.replaceChildren();
  if (state.reconnecting) {
    const b = el("div", "banner banner-warning");
    b.appendChild(createIcon("alert", "icon icon-sm"));
    b.appendChild(
      el(
        "span",
        "banner-text",
        "Sunucu bağlantısı koptu. Otomatik olarak yeniden bağlanılıyor…"
      )
    );
    bannerStack.appendChild(b);
  }

  const warnings = (state.status && state.status.warnings) || [];
  for (const w of warnings) {
    const b = el("div", "banner banner-warning");
    b.appendChild(createIcon("alert", "icon icon-sm"));
    b.appendChild(el("span", "banner-text", w));
    bannerStack.appendChild(b);
  }
}

function updateTopbarStatus() {
  statusPill.classList.remove("is-connected", "is-running", "is-offline");

  if (state.reconnecting) {
    statusPill.classList.add("is-offline");
    statusText.textContent = "Bağlantı koptu";
    return;
  }

  const runningRec = state.recordings.find(
    (r) =>
      r.status === "downloading" ||
      r.status === "analyzing" ||
      r.status === "cutting"
  );

  if (runningRec) {
    statusPill.classList.add("is-running");
    const dateStr = formatStreamDate(
      runningRec.published_at || runningRec.created_at
    );
    const stepStr =
      runningRec.quota_resume_at !== null && runningRec.quota_resume_at !== undefined
        ? "Kota bekleniyor"
        : formatStepName(runningRec.status);
    const pct = Math.max(
      0,
      Math.min(100, Math.round(runningRec.progress_percent || 0))
    );
    statusText.textContent = `${dateStr} · ${stepStr} %${pct}`;
    return;
  }

  if (state.connected) {
    statusPill.classList.add("is-connected");
    statusText.textContent = "Bağlı";
  } else {
    statusText.textContent = "Bağlanıyor";
  }
}

async function refreshStatus() {
  try {
    state.status = await getStatus();
    renderBanners();
    updateTopbarStatus();
  } catch {
    // handled by SSE reconnect
  }
}

async function refreshRecordings() {
  try {
    state.recordings = await getRecordings();
    state.loadingRecordings = false;
    state.recordingsError = null;
    updateTopbarStatus();
    if (activeView && activeView.update) activeView.update();
  } catch (err) {
    state.loadingRecordings = false;
    state.recordingsError = err.message || "Yayınlar alınamadı.";
    if (activeView && activeView.update) activeView.update();
  }
}

async function refreshClips() {
  try {
    state.clips = await getClips();
    state.loadingClips = false;
    state.clipsError = null;
    if (activeView && activeView.update) activeView.update();
  } catch (err) {
    state.loadingClips = false;
    state.clipsError = err.message || "Klipler alınamadı.";
    if (activeView && activeView.update) activeView.update();
  }
}

async function refreshAll() {
  await Promise.all([refreshStatus(), refreshRecordings(), refreshClips()]);
}

function connectEvents() {
  if (eventSource) {
    eventSource.close();
    eventSource = null;
  }

  const es = new EventSource("api/events");
  eventSource = es;

  es.addEventListener("open", () => {
    const wasOffline = state.reconnecting;
    state.connected = true;
    state.reconnecting = false;
    renderBanners();
    updateTopbarStatus();
    if (wasOffline) {
      refreshAll();
    }
  });

  es.addEventListener("error", () => {
    state.connected = false;
    state.reconnecting = true;
    renderBanners();
    updateTopbarStatus();
    es.close();
    eventSource = null;
    if (reconnectTimer === null) {
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        connectEvents();
        // Leads to the login page if the session has ended.
        refreshStatus();
      }, 2500);
    }
  });

  es.addEventListener("progress", (e) => {
    try {
      const evt = JSON.parse(e.data);
      const rec = state.recordings.find((r) => r.id === evt.recording_id);
      if (rec) {
        const prevStatus = rec.status;
        rec.status = evt.status;
        rec.progress_percent = evt.percent;
        rec.progress_message = evt.message;
        if (evt.status === "failed") {
          rec.error_message = evt.message;
        }
        updateTopbarStatus();
        if (activeView && activeView.update && parseRoute(currentHash).name === "yayinlar") {
          activeView.update();
        }
        if (prevStatus !== evt.status || evt.status === "done" || evt.status === "failed") {
          refreshRecordings();
          if (evt.status === "done") {
            refreshClips();
          }
        }
      } else {
        refreshRecordings();
      }
    } catch {
      // ignore malformed event
    }
  });

  es.addEventListener("scan", () => {
    refreshRecordings();
  });

  es.addEventListener("recut", (e) => {
    try {
      const payload = JSON.parse(e.data);
      if (activeView && activeView.onRecutEvent) {
        activeView.onRecutEvent(payload);
      }
    } catch {
      // ignore
    }
  });

  es.addEventListener("recut_done", (e) => {
    try {
      const payload = JSON.parse(e.data);
      if (payload && payload.clip) {
        const idx = state.clips.findIndex((c) => c.id === payload.clip.id);
        if (idx >= 0) {
          state.clips[idx] = { ...state.clips[idx], ...payload.clip };
          // On a low-disk server a saved edit has no file until somebody downloads it.
          state.clips[idx].file_exists = !(state.status && state.status.low_disk);
        }
        if (activeView && activeView.onRecutDone) {
          activeView.onRecutDone(payload.clip);
        } else if (activeView && activeView.update) {
          activeView.update();
        }
      }
    } catch {
      // ignore
    }
  });

  es.addEventListener("source_prepare", (e) => {
    try {
      const payload = JSON.parse(e.data);
      if (payload && payload.state === "ready" && payload.clip) {
        const idx = state.clips.findIndex((c) => c.id === payload.clip.id);
        if (idx >= 0) {
          state.clips[idx] = {
            ...state.clips[idx],
            ...payload.clip,
            source_ready: true,
          };
        }
      }
      if (activeView && activeView.onSourcePrepareEvent) {
        activeView.onSourcePrepareEvent(payload);
      }
    } catch {
      // ignore
    }
  });
}

window.addEventListener("hashchange", renderRoute);
window.addEventListener("beforeunload", (e) => {
  if (activeView && activeView.hasUnsavedChanges && activeView.hasUnsavedChanges()) {
    e.preventDefault();
    e.returnValue = "";
  }
});

// Boot
if (!window.location.hash) {
  window.history.replaceState(null, "", "#/klipler");
}
renderRoute();
refreshAll();
connectEvents();
