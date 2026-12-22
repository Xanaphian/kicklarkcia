"use strict";

(function () {
  const ROUTES = ["klipler", "yayinlar", "ayarlar"];

  const state = {
    activeTab: "klipler",
    clips: [],
    recordings: [],
    selectedRecordingFilter: "all",
    settingsLoaded: false,
    settingsDirty: false,
    clipsLoaded: false,
    recordingsLoaded: false,
    pendingDeleteClipId: null,
    eventSource: null,
  };

  // DOM registries to preserve video playback and half-edited inputs across refreshes
  const clipGroupNodes = new Map(); // recordingId -> { section, titleEl, countEl, gridEl }
  const clipCardNodes = new Map(); // clipId -> controller
  const recordingRowNodes = new Map(); // recordingId -> controller

  const dom = {
    liveIndicator: document.getElementById("live-indicator"),
    startupBanner: document.getElementById("startup-banner"),
    startupWarningList: document.getElementById("startup-warning-list"),
    tabs: {
      klipler: document.getElementById("tab-klipler"),
      yayinlar: document.getElementById("tab-yayinlar"),
      ayarlar: document.getElementById("tab-ayarlar"),
    },
    panels: {
      klipler: document.getElementById("panel-klipler"),
      yayinlar: document.getElementById("panel-yayinlar"),
      ayarlar: document.getElementById("panel-ayarlar"),
    },
    clipsSummary: document.getElementById("clips-summary"),
    clipsFilter: document.getElementById("clips-recording-filter"),
    clipsLoading: document.getElementById("clips-loading"),
    clipsError: document.getElementById("clips-error"),
    clipsEmpty: document.getElementById("clips-empty"),
    clipsGroups: document.getElementById("clips-groups"),

    recordingsSummary: document.getElementById("recordings-summary"),
    btnScanNow: document.getElementById("btn-scan-now"),
    scanFeedback: document.getElementById("scan-feedback"),
    recordingsLoading: document.getElementById("recordings-loading"),
    recordingsError: document.getElementById("recordings-error"),
    recordingsEmpty: document.getElementById("recordings-empty"),
    recordingsList: document.getElementById("recordings-list"),

    settingsLoading: document.getElementById("settings-loading"),
    settingsError: document.getElementById("settings-error"),
    settingsFeedback: document.getElementById("settings-feedback"),
    settingsForm: document.getElementById("settings-form"),
    btnSaveSettings: document.getElementById("btn-save-settings"),
    settingChannel: document.getElementById("setting-channel"),
    settingPoll: document.getElementById("setting-poll"),
    settingBackend: document.getElementById("setting-backend"),
    settingAgyModel: document.getElementById("setting-agy-model"),
    fieldAgyModel: document.getElementById("field-agy-model"),
    fieldGeminiModel: document.getElementById("field-gemini-model"),
    settingModel: document.getElementById("setting-model"),
    settingFullHd: document.getElementById("setting-full-hd"),
    settingLayout: document.getElementById("setting-layout"),
    settingMinClip: document.getElementById("setting-min-clip"),
    settingMaxClip: document.getElementById("setting-max-clip"),
    settingCamX: document.getElementById("setting-cam-x"),
    settingCamY: document.getElementById("setting-cam-y"),
    settingCamW: document.getElementById("setting-cam-w"),
    settingCamH: document.getElementById("setting-cam-h"),
    cameraCanvas: document.getElementById("camera-preview-canvas"),

    deleteDialog: document.getElementById("delete-dialog"),
    deleteDialogBody: document.getElementById("delete-dialog-body"),
    deleteDialogError: document.getElementById("delete-dialog-error"),
    btnDeleteCancel: document.getElementById("btn-delete-cancel"),
    btnDeleteConfirm: document.getElementById("btn-delete-confirm"),
  };

  // ---- HTTP helpers ----

  async function apiRequest(url, options) {
    const opts = options || {};
    const headers = Object.assign({}, opts.headers || {});
    const method = (opts.method || "GET").toUpperCase();
    if (method !== "GET" && method !== "HEAD" && opts.body !== undefined) {
      headers["Content-Type"] = "application/json";
    }
    const resp = await fetch(url, {
      method: method,
      headers: headers,
      body: opts.body !== undefined ? JSON.stringify(opts.body) : undefined,
      credentials: "same-origin",
    });

    let payload = null;
    const contentType = resp.headers.get("content-type") || "";
    if (contentType.includes("application/json")) {
      try {
        payload = await resp.json();
      } catch (_e) {
        payload = null;
      }
    }

    if (!resp.ok) {
      const msg =
        (payload && typeof payload.error === "string" && payload.error) ||
        "Sunucu hatası (" + resp.status + ").";
      const err = new Error(msg);
      err.status = resp.status;
      throw err;
    }
    return payload;
  }

  // ---- Formatting & Parsing ----

  function formatTimestamp(sec) {
    if (!Number.isFinite(sec) || sec < 0) return "00:00";
    const totalTenths = Math.round(sec * 10);
    const whole = Math.floor(totalTenths / 10);
    const tenths = totalTenths % 10;
    const hours = Math.floor(whole / 3600);
    const minutes = Math.floor((whole % 3600) / 60);
    const seconds = whole % 60;
    const mm = String(minutes).padStart(2, "0");
    const ss = String(seconds).padStart(2, "0");
    const frac = tenths > 0 ? "." + tenths : "";
    if (hours > 0) {
      return hours + ":" + mm + ":" + ss + frac;
    }
    return mm + ":" + ss + frac;
  }

  function parseTimeInput(raw) {
    const trimmed = String(raw || "").trim();
    if (!trimmed) {
      return { error: "Zaman alanı boş bırakılamaz." };
    }
    const parts = trimmed.split(":");
    if (parts.length !== 2 && parts.length !== 3) {
      return { error: "Zaman biçimi DD:SS veya S:DD:SS olmalıdır (ör. 01:25 veya 1:05:30)." };
    }

    let hours = 0;
    let minutesStr = "";
    let secondsStr = "";
    if (parts.length === 3) {
      if (!/^\d+$/.test(parts[0])) {
        return { error: "Saat bölümü geçersiz." };
      }
      hours = Number(parts[0]);
      minutesStr = parts[1];
      secondsStr = parts[2];
    } else {
      minutesStr = parts[0];
      secondsStr = parts[1];
    }

    if (!/^\d+$/.test(minutesStr)) {
      return { error: "Dakika bölümü geçersiz." };
    }
    if (!/^\d+(?:\.\d+)?$/.test(secondsStr)) {
      return { error: "Saniye bölümü geçersiz." };
    }

    const minutes = Number(minutesStr);
    const seconds = Number(secondsStr);

    if (parts.length === 3 && minutes >= 60) {
      return { error: "Saat belirtildiğinde dakika 0 ile 59 arasında olmalıdır." };
    }
    if (seconds >= 60) {
      return { error: "Saniye 0 ile 59 arasında olmalıdır." };
    }

    const total = hours * 3600 + minutes * 60 + seconds;
    if (!Number.isFinite(total) || total < 0) {
      return { error: "Geçersiz zaman değeri." };
    }
    return { seconds: total };
  }

  function formatDurationHuman(sec) {
    if (sec === null || sec === undefined || !Number.isFinite(sec) || sec < 0) {
      return "Süre bilinmiyor";
    }
    const whole = Math.round(sec);
    const h = Math.floor(whole / 3600);
    const m = Math.floor((whole % 3600) / 60);
    const s = whole % 60;
    if (h > 0) {
      return h + " sa " + m + " dk";
    }
    if (m > 0) {
      return m + " dk " + s + " sn";
    }
    return s + " sn";
  }

  const dateFormatter = new Intl.DateTimeFormat("tr-TR", {
    dateStyle: "medium",
    timeStyle: "short",
  });

  function formatLocalDate(unixSec) {
    if (!unixSec || !Number.isFinite(unixSec)) {
      return "Tarih bilinmiyor";
    }
    return dateFormatter.format(new Date(unixSec * 1000));
  }

  function layoutLabel(layout) {
    if (layout === "larkcia") return "Larkcia";
    if (layout === "split") return "Bölünmüş";
    return "Bulanık";
  }

  function isQuotaPausedRecording(rec) {
    if (!rec || rec.status !== "analyzing") return false;
    if (rec.quota_resume_at !== null && rec.quota_resume_at !== undefined) {
      return true;
    }
    return String(rec.progress_message || "").toLowerCase().includes("kotası doldu");
  }

  function recordingStatusMeta(rec) {
    if (rec.is_live) {
      return { label: "Canlı yayın", kind: "active" };
    }
    switch (rec.status) {
      case "found":
        return rec.queued
          ? { label: "Sırada", kind: "active" }
          : { label: "Bulundu", kind: "neutral" };
      case "downloading":
        return { label: "İndiriliyor", kind: "active" };
      case "analyzing":
        return isQuotaPausedRecording(rec)
          ? { label: "Kota bekleniyor", kind: "warning" }
          : { label: "Analiz ediliyor", kind: "active" };
      case "cutting":
        return { label: "Klipler kesiliyor", kind: "active" };
      case "done":
        return { label: "Tamamlandı", kind: "done" };
      case "failed":
        return { label: "Hata", kind: "failed" };
      default:
        return { label: String(rec.status || "Bilinmiyor"), kind: "neutral" };
    }
  }

  function availabilityLabel(av) {
    if (av === "subscriber_only") return "Abonelere özel";
    if (av === "private") return "Gizli kayıt";
    return "";
  }

  // ---- Routing ----

  function parseRouteFromHash() {
    const raw = (window.location.hash || "").replace(/^#\/?/, "").trim().toLowerCase();
    if (ROUTES.includes(raw)) {
      return raw;
    }
    return "klipler";
  }

  function activateTab(tabName) {
    state.activeTab = tabName;
    for (const key of ROUTES) {
      const selected = key === tabName;
      dom.tabs[key].setAttribute("aria-selected", selected ? "true" : "false");
      dom.panels[key].hidden = !selected;
    }

    if (tabName === "klipler") {
      refreshClips();
    } else if (tabName === "yayinlar") {
      refreshRecordings();
    } else if (tabName === "ayarlar") {
      if (!state.settingsLoaded || !state.settingsDirty) {
        loadSettings();
      }
    }
  }

  // ---- Startup Status & Warnings ----

  async function refreshStatus() {
    try {
      const status = await apiRequest("/api/status");
      renderStartupWarnings(status.warnings || []);
      updateLiveIndicator(status.active_progress, true);
    } catch (_err) {
      updateLiveIndicator(null, false);
    }
  }

  function renderStartupWarnings(warnings) {
    dom.startupWarningList.replaceChildren();
    if (!warnings || warnings.length === 0) {
      dom.startupBanner.hidden = true;
      return;
    }
    for (const msg of warnings) {
      const li = document.createElement("li");
      li.textContent = msg;
      dom.startupWarningList.appendChild(li);
    }
    dom.startupBanner.hidden = false;
  }

  function updateLiveIndicator(progress, connected) {
    dom.liveIndicator.classList.remove("live-indicator-active");
    if (!connected) {
      dom.liveIndicator.textContent = "Sunucu bağlantısı kesildi";
      return;
    }
    if (
      progress &&
      (progress.status === "downloading" ||
        progress.status === "analyzing" ||
        progress.status === "cutting")
    ) {
      const pct = Math.round(progress.percent || 0);
      const msg = progress.message ? progress.message : "İşleniyor";
      dom.liveIndicator.textContent = msg + " (%" + pct + ")";
      dom.liveIndicator.classList.add("live-indicator-active");
    } else {
      dom.liveIndicator.textContent = "Hazır";
    }
  }

  // ---- Klipler Tab ----

  async function refreshClips() {
    if (!state.clipsLoaded) {
      dom.clipsLoading.hidden = false;
    }
    try {
      const [clips, recordings] = await Promise.all([
        apiRequest("/api/clips"),
        apiRequest("/api/recordings"),
      ]);
      state.clips = Array.isArray(clips) ? clips : [];
      state.recordings = Array.isArray(recordings) ? recordings : [];
      state.clipsLoaded = true;
      state.recordingsLoaded = true;
      dom.clipsLoading.hidden = true;
      dom.clipsError.hidden = true;
      syncRecordingFilterOptions();
      renderClips();
    } catch (err) {
      dom.clipsLoading.hidden = true;
      dom.clipsError.textContent = "Klipler alınamadı: " + err.message;
      dom.clipsError.hidden = false;
    }
  }

  function syncRecordingFilterOptions() {
    const current = state.selectedRecordingFilter;
    const select = dom.clipsFilter;
    const recMap = new Map();
    for (const r of state.recordings) {
      recMap.set(String(r.id), r.title || "Yayın #" + r.id);
    }
    for (const c of state.clips) {
      const key = String(c.recording_id);
      if (!recMap.has(key)) {
        recMap.set(key, c.recording_title || "Yayın #" + c.recording_id);
      }
    }

    const desiredValues = ["all", ...recMap.keys()];
    const existingValues = Array.from(select.options).map((o) => o.value);
    const sameList =
      desiredValues.length === existingValues.length &&
      desiredValues.every((v, idx) => v === existingValues[idx]);

    if (!sameList) {
      select.replaceChildren();
      const allOpt = document.createElement("option");
      allOpt.value = "all";
      allOpt.textContent = "Tüm yayınlar";
      select.appendChild(allOpt);
      for (const [id, title] of recMap.entries()) {
        const opt = document.createElement("option");
        opt.value = id;
        opt.textContent = title;
        select.appendChild(opt);
      }
    }

    if (desiredValues.includes(current)) {
      select.value = current;
    } else {
      state.selectedRecordingFilter = "all";
      select.value = "all";
    }
  }

  function renderClips() {
    const filter = state.selectedRecordingFilter;
    const filtered = state.clips.filter((c) => {
      if (filter === "all") return true;
      return String(c.recording_id) === filter;
    });

    dom.clipsSummary.textContent =
      filtered.length === 0
        ? "0 klip"
        : filtered.length + " klip gösteriliyor";
    dom.clipsEmpty.hidden = filtered.length > 0;

    // Remove cards that no longer exist in state.clips at all
    const validClipIds = new Set(state.clips.map((c) => c.id));
    for (const [clipId, ctrl] of clipCardNodes.entries()) {
      if (!validClipIds.has(clipId)) {
        ctrl.root.remove();
        clipCardNodes.delete(clipId);
      }
    }

    // Group clips by recording_id while keeping stable recording order
    const groupsByRec = new Map();
    for (const clip of state.clips) {
      if (!groupsByRec.has(clip.recording_id)) {
        groupsByRec.set(clip.recording_id, {
          recordingId: clip.recording_id,
          title: clip.recording_title || "Yayın #" + clip.recording_id,
          clips: [],
        });
      }
      groupsByRec.get(clip.recording_id).clips.push(clip);
    }

    // Remove empty group containers
    for (const [recId, groupNode] of clipGroupNodes.entries()) {
      if (!groupsByRec.has(recId)) {
        groupNode.section.remove();
        clipGroupNodes.delete(recId);
      }
    }

    for (const group of groupsByRec.values()) {
      let groupNode = clipGroupNodes.get(group.recordingId);
      if (!groupNode) {
        groupNode = createClipGroupNode(group.recordingId);
        clipGroupNodes.set(group.recordingId, groupNode);
        dom.clipsGroups.appendChild(groupNode.section);
      }

      const visibleGroup = filter === "all" || String(group.recordingId) === filter;
      groupNode.section.hidden = !visibleGroup;
      groupNode.titleEl.textContent = group.title;
      groupNode.countEl.textContent = group.clips.length + " klip";

      for (const clip of group.clips) {
        let ctrl = clipCardNodes.get(clip.id);
        if (!ctrl) {
          ctrl = createClipCardController(clip);
          clipCardNodes.set(clip.id, ctrl);
          groupNode.gridEl.appendChild(ctrl.root);
        }
        updateClipCardController(ctrl, clip);
      }
    }
  }

  function createClipGroupNode(recordingId) {
    const section = document.createElement("section");
    section.className = "clip-group";
    section.dataset.recordingId = String(recordingId);

    const header = document.createElement("div");
    header.className = "clip-group-header";

    const titleEl = document.createElement("h3");
    titleEl.className = "clip-group-title";

    const countEl = document.createElement("span");
    countEl.className = "clip-group-count";

    header.appendChild(titleEl);
    header.appendChild(countEl);

    const gridEl = document.createElement("div");
    gridEl.className = "clips-grid";

    section.appendChild(header);
    section.appendChild(gridEl);

    return { section, titleEl, countEl, gridEl };
  }

  function createClipCardController(clip) {
    const root = document.createElement("article");
    root.className = "clip-card";
    root.dataset.clipId = String(clip.id);

    const videoFrame = document.createElement("div");
    videoFrame.className = "video-frame";

    const videoEl = document.createElement("video");
    videoEl.className = "clip-video";
    videoEl.controls = true;
    videoEl.preload = "metadata";
    videoEl.playsInline = true;

    const placeholderEl = document.createElement("div");
    placeholderEl.className = "video-placeholder";
    placeholderEl.textContent = "Klip dosyası hazırlanıyor...";

    videoFrame.appendChild(videoEl);
    videoFrame.appendChild(placeholderEl);

    const body = document.createElement("div");
    body.className = "clip-body";

    const head = document.createElement("div");
    head.className = "clip-head";

    const titleEl = document.createElement("h4");
    titleEl.className = "clip-title";

    const scoreEl = document.createElement("span");
    scoreEl.className = "score-badge";

    head.appendChild(titleEl);
    head.appendChild(scoreEl);

    const reasonEl = document.createElement("p");
    reasonEl.className = "clip-reason";

    const metaEl = document.createElement("div");
    metaEl.className = "clip-meta";

    const timeRangeEl = document.createElement("span");
    const layoutBadgeEl = document.createElement("span");
    metaEl.appendChild(timeRangeEl);
    metaEl.appendChild(layoutBadgeEl);

    const recutNoticeEl = document.createElement("div");
    recutNoticeEl.className = "recut-notice";
    recutNoticeEl.hidden = true;

    // Edit form
    const form = document.createElement("form");
    form.className = "clip-edit-form";
    form.noValidate = true;

    const editGrid = document.createElement("div");
    editGrid.className = "clip-edit-grid";

    const startId = "clip-start-" + clip.id;
    const endId = "clip-end-" + clip.id;
    const layoutId = "clip-layout-" + clip.id;
    const focusId = "clip-focus-" + clip.id;
    const titleInputId = "clip-title-input-" + clip.id;

    const startField = document.createElement("div");
    startField.className = "clip-field";
    const startLabel = document.createElement("label");
    startLabel.htmlFor = startId;
    startLabel.textContent = "Başlangıç (DD:SS)";
    const startInput = document.createElement("input");
    startInput.id = startId;
    startInput.type = "text";
    startInput.className = "text-input text-input-mono";
    startInput.autocomplete = "off";
    startField.appendChild(startLabel);
    startField.appendChild(startInput);

    const endField = document.createElement("div");
    endField.className = "clip-field";
    const endLabel = document.createElement("label");
    endLabel.htmlFor = endId;
    endLabel.textContent = "Bitiş (DD:SS)";
    const endInput = document.createElement("input");
    endInput.id = endId;
    endInput.type = "text";
    endInput.className = "text-input text-input-mono";
    endInput.autocomplete = "off";
    endField.appendChild(endLabel);
    endField.appendChild(endInput);

    const layoutField = document.createElement("div");
    layoutField.className = "clip-field clip-edit-full";
    const layoutLabelEl = document.createElement("label");
    layoutLabelEl.htmlFor = layoutId;
    layoutLabelEl.textContent = "Düzen";
    const layoutSelect = document.createElement("select");
    layoutSelect.id = layoutId;
    layoutSelect.className = "select-input";
    const optLarkcia = document.createElement("option");
    optLarkcia.value = "larkcia";
    optLarkcia.textContent = "Başlıklı dikey (larkcia)";
    const optBlur = document.createElement("option");
    optBlur.value = "blur";
    optBlur.textContent = "Bulanık arka plan";
    const optSplit = document.createElement("option");
    optSplit.value = "split";
    optSplit.textContent = "Bölünmüş (kamera + oyun)";
    layoutSelect.appendChild(optLarkcia);
    layoutSelect.appendChild(optBlur);
    layoutSelect.appendChild(optSplit);
    layoutField.appendChild(layoutLabelEl);
    layoutField.appendChild(layoutSelect);

    const focusField = document.createElement("div");
    focusField.className = "clip-field clip-edit-full";
    const focusHead = document.createElement("div");
    focusHead.className = "clip-field-head";
    const focusLabelEl = document.createElement("label");
    focusLabelEl.htmlFor = focusId;
    focusLabelEl.textContent = "Kadraj (sol - sağ)";
    const focusValueEl = document.createElement("span");
    focusValueEl.className = "focus-value";
    focusValueEl.textContent = "%50";
    focusHead.appendChild(focusLabelEl);
    focusHead.appendChild(focusValueEl);
    const focusInput = document.createElement("input");
    focusInput.id = focusId;
    focusInput.type = "range";
    focusInput.min = "0";
    focusInput.max = "100";
    focusInput.step = "1";
    focusInput.className = "range-input";
    focusField.appendChild(focusHead);
    focusField.appendChild(focusInput);

    const titleField = document.createElement("div");
    titleField.className = "clip-field clip-edit-full";
    const titleInputLabel = document.createElement("label");
    titleInputLabel.htmlFor = titleInputId;
    titleInputLabel.textContent = "Başlık";
    const titleInput = document.createElement("input");
    titleInput.id = titleInputId;
    titleInput.type = "text";
    titleInput.className = "text-input";
    titleInput.autocomplete = "off";
    titleField.appendChild(titleInputLabel);
    titleField.appendChild(titleInput);

    editGrid.appendChild(startField);
    editGrid.appendChild(endField);
    editGrid.appendChild(layoutField);
    editGrid.appendChild(focusField);
    editGrid.appendChild(titleField);

    const formErrorEl = document.createElement("div");
    formErrorEl.className = "clip-form-error";
    formErrorEl.hidden = true;

    const actions = document.createElement("div");
    actions.className = "clip-actions";

    const btnRecut = document.createElement("button");
    btnRecut.type = "submit";
    btnRecut.className = "btn btn-primary";
    btnRecut.textContent = "Yeniden kes";

    const btnDownload = document.createElement("a");
    btnDownload.className = "btn btn-secondary";
    btnDownload.textContent = "İndir";
    btnDownload.href = "/api/clips/" + clip.id + "/download";
    btnDownload.setAttribute("download", "");

    const btnDelete = document.createElement("button");
    btnDelete.type = "button";
    btnDelete.className = "btn btn-danger";
    btnDelete.textContent = "Sil";

    actions.appendChild(btnRecut);
    actions.appendChild(btnDownload);
    actions.appendChild(btnDelete);

    form.appendChild(editGrid);
    form.appendChild(formErrorEl);
    form.appendChild(actions);

    body.appendChild(head);
    body.appendChild(reasonEl);
    body.appendChild(metaEl);
    body.appendChild(recutNoticeEl);
    body.appendChild(form);

    root.appendChild(videoFrame);
    root.appendChild(body);

    const ctrl = {
      clipId: clip.id,
      root,
      videoEl,
      placeholderEl,
      titleEl,
      scoreEl,
      reasonEl,
      timeRangeEl,
      layoutBadgeEl,
      recutNoticeEl,
      startInput,
      endInput,
      layoutSelect,
      focusInput,
      focusValueEl,
      titleInput,
      formErrorEl,
      btnRecut,
      btnDownload,
      btnDelete,
      dirty: false,
      loadedVideoKey: null,
      latestClip: clip,
    };

    const markDirty = function () {
      ctrl.dirty = true;
      ctrl.formErrorEl.hidden = true;
    };
    startInput.addEventListener("input", markDirty);
    endInput.addEventListener("input", markDirty);
    layoutSelect.addEventListener("change", markDirty);
    titleInput.addEventListener("input", markDirty);
    focusInput.addEventListener("input", function () {
      ctrl.focusValueEl.textContent = "%" + ctrl.focusInput.value;
      markDirty();
    });

    const submitRecut = async function () {
      if (ctrl.btnRecut.disabled) {
        return;
      }
      ctrl.formErrorEl.hidden = true;

      const startParsed = parseTimeInput(ctrl.startInput.value);
      if (startParsed.error) {
        ctrl.formErrorEl.textContent = "Başlangıç: " + startParsed.error;
        ctrl.formErrorEl.hidden = false;
        return;
      }

      const endParsed = parseTimeInput(ctrl.endInput.value);
      if (endParsed.error) {
        ctrl.formErrorEl.textContent = "Bitiş: " + endParsed.error;
        ctrl.formErrorEl.hidden = false;
        return;
      }

      if (startParsed.seconds >= endParsed.seconds) {
        ctrl.formErrorEl.textContent = "Başlangıç zamanı bitiş zamanından küçük olmalıdır.";
        ctrl.formErrorEl.hidden = false;
        return;
      }

      if (endParsed.seconds - startParsed.seconds < 1) {
        ctrl.formErrorEl.textContent = "Klip süresi en az 1 saniye olmalıdır.";
        ctrl.formErrorEl.hidden = false;
        return;
      }

      const cleanTitle = ctrl.titleInput.value.trim();
      if (!cleanTitle) {
        ctrl.formErrorEl.textContent = "Klip başlığı boş olamaz.";
        ctrl.formErrorEl.hidden = false;
        return;
      }

      const focusX = Math.max(0, Math.min(1, Number(ctrl.focusInput.value) / 100));

      ctrl.btnRecut.disabled = true;
      ctrl.focusInput.disabled = true;
      ctrl.btnRecut.textContent = "Gönderiliyor...";

      try {
        const res = await apiRequest("/api/clips/" + ctrl.clipId + "/recut", {
          method: "POST",
          body: {
            start_sec: startParsed.seconds,
            end_sec: endParsed.seconds,
            layout: ctrl.layoutSelect.value,
            focus_x: focusX,
            title: cleanTitle,
          },
        });
        ctrl.dirty = false;
        applyRecutStateToClip(ctrl.clipId, res.recut);
      } catch (err) {
        ctrl.formErrorEl.textContent = err.message;
        ctrl.formErrorEl.hidden = false;
        ctrl.btnRecut.disabled = false;
        ctrl.focusInput.disabled = false;
        ctrl.btnRecut.textContent = "Yeniden kes";
      }
    };

    focusInput.addEventListener("change", function () {
      ctrl.focusValueEl.textContent = "%" + ctrl.focusInput.value;
      submitRecut();
    });

    form.addEventListener("submit", function (ev) {
      ev.preventDefault();
      submitRecut();
    });

    btnDelete.addEventListener("click", function () {
      openDeleteDialog(ctrl.latestClip);
    });

    return ctrl;
  }

  function updateClipCardController(ctrl, clip) {
    ctrl.latestClip = clip;
    ctrl.titleEl.textContent = clip.title;
    ctrl.scoreEl.textContent = clip.score + " / 100";
    ctrl.reasonEl.textContent = clip.reason || "Seçilme nedeni belirtilmedi.";

    const dur = Math.max(0, Math.round(clip.end_sec - clip.start_sec));
    ctrl.timeRangeEl.textContent =
      formatTimestamp(clip.start_sec) +
      " – " +
      formatTimestamp(clip.end_sec) +
      " (" +
      dur +
      " sn)";
    ctrl.layoutBadgeEl.textContent = layoutLabel(clip.layout);

    // Preserve active video playback: only change src when file becomes available or updated_at changes
    if (clip.file_exists) {
      const videoKey = clip.id + ":" + clip.updated_at;
      ctrl.videoEl.hidden = false;
      ctrl.placeholderEl.hidden = true;
      if (ctrl.loadedVideoKey !== videoKey) {
        ctrl.loadedVideoKey = videoKey;
        ctrl.videoEl.src = "/api/clips/" + clip.id + "/video?v=" + encodeURIComponent(String(clip.updated_at));
      }
      ctrl.btnDownload.hidden = false;
    } else {
      ctrl.videoEl.hidden = true;
      ctrl.placeholderEl.hidden = false;
      ctrl.btnDownload.hidden = true;
    }

    // Never overwrite inputs while user has edited them or focused inside the card
    const activeEl = document.activeElement;
    const hasFocus = activeEl && ctrl.root.contains(activeEl);
    if (!ctrl.dirty && !hasFocus) {
      ctrl.startInput.value = formatTimestamp(clip.start_sec);
      ctrl.endInput.value = formatTimestamp(clip.end_sec);
      ctrl.layoutSelect.value = clip.layout;
      const focusPct = Math.round(
        Math.max(0, Math.min(1, Number.isFinite(clip.focus_x) ? clip.focus_x : 0.5)) * 100
      );
      ctrl.focusInput.value = String(focusPct);
      ctrl.focusValueEl.textContent = "%" + focusPct;
      ctrl.titleInput.value = clip.title;
    }

    // Recut state
    const recut = clip.recut;
    if (recut && recut.status === "running") {
      ctrl.recutNoticeEl.className = "recut-notice";
      ctrl.recutNoticeEl.textContent = "Yeniden kesiliyor... Mevcut klip bu sırada izlenebilir.";
      ctrl.recutNoticeEl.hidden = false;
      ctrl.btnRecut.disabled = true;
      ctrl.focusInput.disabled = true;
      ctrl.btnRecut.textContent = "Kesiliyor...";
      ctrl.btnDelete.disabled = true;
    } else if (recut && recut.status === "failed") {
      ctrl.recutNoticeEl.className = "recut-notice recut-notice-error";
      ctrl.recutNoticeEl.textContent =
        "Yeniden kesme başarısız oldu: " + (recut.error || "Bilinmeyen hata.");
      ctrl.recutNoticeEl.hidden = false;
      ctrl.btnRecut.disabled = false;
      ctrl.focusInput.disabled = false;
      ctrl.btnRecut.textContent = "Yeniden kes";
      ctrl.btnDelete.disabled = false;
    } else {
      ctrl.recutNoticeEl.hidden = true;
      ctrl.btnRecut.disabled = false;
      ctrl.focusInput.disabled = false;
      ctrl.btnRecut.textContent = "Yeniden kes";
      ctrl.btnDelete.disabled = false;
    }
  }

  function applyRecutStateToClip(clipId, recutState) {
    for (const clip of state.clips) {
      if (clip.id === clipId) {
        clip.recut = recutState;
        const ctrl = clipCardNodes.get(clipId);
        if (ctrl) {
          updateClipCardController(ctrl, clip);
        }
        break;
      }
    }
  }

  function applyRecutDone(updatedClip) {
    let found = false;
    for (let i = 0; i < state.clips.length; i += 1) {
      if (state.clips[i].id === updatedClip.id) {
        const prev = state.clips[i];
        state.clips[i] = Object.assign({}, prev, updatedClip, {
          recut: null,
          file_exists: true,
        });
        const ctrl = clipCardNodes.get(updatedClip.id);
        if (ctrl) {
          ctrl.dirty = false;
          updateClipCardController(ctrl, state.clips[i]);
        }
        found = true;
        break;
      }
    }
    if (!found) {
      refreshClips();
    }
  }

  // ---- Delete Confirmation Dialog ----

  function openDeleteDialog(clip) {
    state.pendingDeleteClipId = clip.id;
    dom.deleteDialogBody.textContent =
      "\"" + clip.title + "\" klibini kalıcı olarak silmek istediğinize emin misiniz?";
    dom.deleteDialogError.hidden = true;
    dom.btnDeleteConfirm.disabled = false;
    dom.btnDeleteConfirm.textContent = "Evet, sil";
    if (typeof dom.deleteDialog.showModal === "function") {
      dom.deleteDialog.showModal();
    } else {
      dom.deleteDialog.setAttribute("open", "");
    }
  }

  function closeDeleteDialog() {
    state.pendingDeleteClipId = null;
    if (typeof dom.deleteDialog.close === "function") {
      dom.deleteDialog.close();
    } else {
      dom.deleteDialog.removeAttribute("open");
    }
  }

  async function confirmDeleteClip() {
    const clipId = state.pendingDeleteClipId;
    if (clipId === null) return;
    dom.btnDeleteConfirm.disabled = true;
    dom.btnDeleteConfirm.textContent = "Siliniyor...";
    dom.deleteDialogError.hidden = true;

    try {
      await apiRequest("/api/clips/" + clipId, { method: "DELETE" });
      state.clips = state.clips.filter((c) => c.id !== clipId);
      closeDeleteDialog();
      renderClips();
    } catch (err) {
      dom.deleteDialogError.textContent = err.message;
      dom.deleteDialogError.hidden = false;
      dom.btnDeleteConfirm.disabled = false;
      dom.btnDeleteConfirm.textContent = "Evet, sil";
    }
  }

  // ---- Yayınlar Tab ----

  async function refreshRecordings() {
    if (!state.recordingsLoaded) {
      dom.recordingsLoading.hidden = false;
    }
    try {
      const recordings = await apiRequest("/api/recordings");
      state.recordings = Array.isArray(recordings) ? recordings : [];
      state.recordingsLoaded = true;
      dom.recordingsLoading.hidden = true;
      dom.recordingsError.hidden = true;
      renderRecordings();
    } catch (err) {
      dom.recordingsLoading.hidden = true;
      dom.recordingsError.textContent = "Yayınlar alınamadı: " + err.message;
      dom.recordingsError.hidden = false;
    }
  }

  function renderRecordings() {
    dom.recordingsSummary.textContent =
      state.recordings.length + " kayıt listeleniyor";
    dom.recordingsEmpty.hidden = state.recordings.length > 0;

    const validIds = new Set(state.recordings.map((r) => r.id));
    for (const [recId, ctrl] of recordingRowNodes.entries()) {
      if (!validIds.has(recId)) {
        ctrl.root.remove();
        recordingRowNodes.delete(recId);
      }
    }

    for (const rec of state.recordings) {
      let ctrl = recordingRowNodes.get(rec.id);
      if (!ctrl) {
        ctrl = createRecordingRowController(rec);
        recordingRowNodes.set(rec.id, ctrl);
        dom.recordingsList.appendChild(ctrl.root);
      }
      updateRecordingRowController(ctrl, rec);
    }
  }

  function createRecordingRowController(rec) {
    const root = document.createElement("article");
    root.className = "recording-card";
    root.dataset.recordingId = String(rec.id);

    const top = document.createElement("div");
    top.className = "recording-top";

    const info = document.createElement("div");
    info.className = "recording-info";

    const titleEl = document.createElement("h3");
    titleEl.className = "recording-title";

    const meta = document.createElement("div");
    meta.className = "recording-meta";

    const dateEl = document.createElement("span");
    const durationEl = document.createElement("span");
    const availabilityEl = document.createElement("span");
    const clipsCountEl = document.createElement("span");
    meta.appendChild(dateEl);
    meta.appendChild(durationEl);
    meta.appendChild(availabilityEl);
    meta.appendChild(clipsCountEl);

    info.appendChild(titleEl);
    info.appendChild(meta);

    const statusBadge = document.createElement("span");
    statusBadge.className = "status-badge";

    top.appendChild(info);
    top.appendChild(statusBadge);

    const progressWrap = document.createElement("div");
    progressWrap.className = "progress-wrap";
    progressWrap.hidden = true;

    const progressBar = document.createElement("progress");
    progressBar.className = "progress-bar";
    progressBar.max = 100;
    progressBar.value = 0;

    const progressText = document.createElement("div");
    progressText.className = "progress-text";
    const progressMsgEl = document.createElement("span");
    const progressPctEl = document.createElement("span");
    progressText.appendChild(progressMsgEl);
    progressText.appendChild(progressPctEl);

    progressWrap.appendChild(progressBar);
    progressWrap.appendChild(progressText);

    const warningEl = document.createElement("div");
    warningEl.className = "recording-warning";
    warningEl.hidden = true;

    const errorEl = document.createElement("div");
    errorEl.className = "recording-error";
    errorEl.hidden = true;

    const actions = document.createElement("div");
    actions.className = "recording-actions";

    const btnAction = document.createElement("button");
    btnAction.type = "button";
    btnAction.className = "btn btn-primary";
    btnAction.hidden = true;

    const btnViewClips = document.createElement("button");
    btnViewClips.type = "button";
    btnViewClips.className = "btn btn-secondary";
    btnViewClips.textContent = "Klipleri gör";
    btnViewClips.hidden = true;

    const rowFeedback = document.createElement("span");
    rowFeedback.className = "muted-text";

    actions.appendChild(btnAction);
    actions.appendChild(btnViewClips);
    actions.appendChild(rowFeedback);

    root.appendChild(top);
    root.appendChild(progressWrap);
    root.appendChild(warningEl);
    root.appendChild(errorEl);
    root.appendChild(actions);

    const ctrl = {
      id: rec.id,
      root,
      titleEl,
      dateEl,
      durationEl,
      availabilityEl,
      clipsCountEl,
      statusBadge,
      progressWrap,
      progressBar,
      progressMsgEl,
      progressPctEl,
      warningEl,
      errorEl,
      btnAction,
      btnViewClips,
      rowFeedback,
      latest: rec,
    };

    btnAction.addEventListener("click", async function () {
      const current = ctrl.latest;
      const isRetry = current.status === "failed";
      const endpoint = isRetry
        ? "/api/recordings/" + current.id + "/retry"
        : "/api/recordings/" + current.id + "/enqueue";

      ctrl.btnAction.disabled = true;
      ctrl.rowFeedback.textContent = "Sıraya alınıyor...";
      try {
        const updated = await apiRequest(endpoint, { method: "POST" });
        ctrl.rowFeedback.textContent = "";
        updateSingleRecording(updated);
      } catch (err) {
        ctrl.rowFeedback.textContent = err.message;
        ctrl.btnAction.disabled = false;
      }
    });

    btnViewClips.addEventListener("click", function () {
      state.selectedRecordingFilter = String(ctrl.id);
      window.location.hash = "#/klipler";
    });

    return ctrl;
  }

  function updateRecordingRowController(ctrl, rec) {
    ctrl.latest = rec;
    ctrl.titleEl.textContent = rec.title || "Yayın #" + rec.id;
    ctrl.dateEl.textContent = formatLocalDate(rec.published_at || rec.created_at);
    ctrl.durationEl.textContent = formatDurationHuman(rec.duration_sec);

    const avText = availabilityLabel(rec.availability);
    ctrl.availabilityEl.textContent = avText;
    ctrl.availabilityEl.hidden = !avText;

    const clipCount = rec.clip_count || 0;
    ctrl.clipsCountEl.textContent = clipCount > 0 ? clipCount + " klip" : "";
    ctrl.clipsCountEl.hidden = clipCount === 0;

    const meta = recordingStatusMeta(rec);
    ctrl.statusBadge.textContent = meta.label;
    ctrl.statusBadge.className = "status-badge";
    if (meta.kind === "active") {
      ctrl.statusBadge.classList.add("status-badge-active");
    } else if (meta.kind === "warning") {
      ctrl.statusBadge.classList.add("status-badge-warning");
    } else if (meta.kind === "done") {
      ctrl.statusBadge.classList.add("status-badge-done");
    } else if (meta.kind === "failed") {
      ctrl.statusBadge.classList.add("status-badge-failed");
    }

    const quotaPaused = isQuotaPausedRecording(rec);
    if (quotaPaused) {
      ctrl.warningEl.textContent =
        rec.progress_message || "Antigravity kotası doldu, bekleniyor.";
      ctrl.warningEl.hidden = false;
    } else {
      ctrl.warningEl.hidden = true;
    }

    const isActive =
      rec.status === "downloading" ||
      rec.status === "analyzing" ||
      rec.status === "cutting";
    const showProgress = isActive || Boolean(rec.progress_message);
    ctrl.progressWrap.hidden = !showProgress;
    if (showProgress) {
      const pct = Math.max(0, Math.min(100, Number(rec.progress_percent) || 0));
      ctrl.progressBar.value = pct;
      ctrl.progressMsgEl.textContent = rec.progress_message || meta.label;
      ctrl.progressPctEl.textContent = "%" + Math.round(pct);
    }

    if (rec.error_message) {
      ctrl.errorEl.textContent = rec.error_message;
      ctrl.errorEl.hidden = false;
    } else {
      ctrl.errorEl.hidden = true;
    }

    if (rec.status === "found" && !rec.queued && !rec.is_live) {
      ctrl.btnAction.hidden = false;
      ctrl.btnAction.disabled = false;
      ctrl.btnAction.textContent = "Klip çıkar";
    } else if (rec.status === "failed") {
      ctrl.btnAction.hidden = false;
      ctrl.btnAction.disabled = false;
      ctrl.btnAction.textContent = "Tekrar dene";
    } else {
      ctrl.btnAction.hidden = true;
    }

    ctrl.btnViewClips.hidden = clipCount === 0;
  }

  function updateSingleRecording(updated) {
    for (let i = 0; i < state.recordings.length; i += 1) {
      if (state.recordings[i].id === updated.id) {
        const merged = Object.assign({}, state.recordings[i], updated);
        state.recordings[i] = merged;
        const ctrl = recordingRowNodes.get(updated.id);
        if (ctrl) {
          updateRecordingRowController(ctrl, merged);
        }
        return;
      }
    }
    refreshRecordings();
  }

  function applyProgressEvent(evt) {
    updateLiveIndicator(evt, true);
    for (let i = 0; i < state.recordings.length; i += 1) {
      const rec = state.recordings[i];
      if (rec.id === evt.recording_id) {
        rec.status = evt.status;
        rec.progress_percent = evt.percent;
        rec.progress_message = evt.message;
        if (evt.status === "failed") {
          rec.error_message = evt.message;
          rec.quota_resume_at = null;
        } else if (
          evt.status !== "analyzing" ||
          !String(evt.message || "").toLowerCase().includes("kotası doldu")
        ) {
          rec.quota_resume_at = null;
        }
        const ctrl = recordingRowNodes.get(rec.id);
        if (ctrl) {
          updateRecordingRowController(ctrl, rec);
        }
        break;
      }
    }
    if (evt.status === "done" || evt.status === "failed") {
      refreshRecordings();
      if (state.activeTab === "klipler") {
        refreshClips();
      }
    }
  }

  async function handleScanNow() {
    dom.btnScanNow.disabled = true;
    dom.btnScanNow.textContent = "Kontrol ediliyor...";
    dom.scanFeedback.hidden = true;
    try {
      const res = await apiRequest("/api/recordings/scan", { method: "POST" });
      dom.scanFeedback.className = "feedback-bar feedback-success";
      dom.scanFeedback.textContent =
        "Tarama tamamlandı (" +
        res.channel +
        "): " +
        res.discovered +
        " yeni, " +
        res.updated +
        " güncellenen, " +
        res.enqueued +
        " sıraya alınan kayıt.";
      dom.scanFeedback.hidden = false;
      await refreshRecordings();
    } catch (err) {
      dom.scanFeedback.className = "feedback-bar feedback-error";
      dom.scanFeedback.textContent = "Tarama başarısız: " + err.message;
      dom.scanFeedback.hidden = false;
    } finally {
      dom.btnScanNow.disabled = false;
      dom.btnScanNow.textContent = "Şimdi kontrol et";
    }
  }

  // ---- Ayarlar Tab ----

  async function loadSettings() {
    dom.settingsLoading.hidden = !state.settingsLoaded ? false : true;
    dom.settingsError.hidden = true;
    try {
      const s = await apiRequest("/api/settings");
      state.settingsLoaded = true;
      state.settingsDirty = false;
      dom.settingsLoading.hidden = true;
      populateSettingsForm(s);
    } catch (err) {
      dom.settingsLoading.hidden = true;
      dom.settingsError.textContent = "Ayarlar yüklenemedi: " + err.message;
      dom.settingsError.hidden = false;
    }
  }

  function toPercent(frac) {
    return Number((Number(frac) * 100).toFixed(2));
  }

  function syncBackendModelFields() {
    const isAgy = (dom.settingBackend.value || "agy") === "agy";
    if (dom.fieldAgyModel) {
      dom.fieldAgyModel.hidden = !isAgy;
    }
    if (dom.fieldGeminiModel) {
      dom.fieldGeminiModel.hidden = isAgy;
    }
  }

  function populateSettingsForm(s) {
    dom.settingChannel.value = s.channel || "";
    dom.settingPoll.value = String(s.poll_interval_sec);
    dom.settingBackend.value = s.analysis_backend || "agy";
    dom.settingAgyModel.value = s.agy_model || "";
    dom.settingModel.value = s.gemini_model || "";
    dom.settingFullHd.checked = Boolean(s.full_hd_download);
    dom.settingLayout.value = s.default_layout || "larkcia";
    dom.settingMinClip.value = String(s.min_clip_sec);
    dom.settingMaxClip.value = String(s.max_clip_sec);

    const rect = s.camera_rect || { x: 0.72, y: 0.04, w: 0.26, h: 0.3 };
    dom.settingCamX.value = String(toPercent(rect.x));
    dom.settingCamY.value = String(toPercent(rect.y));
    dom.settingCamW.value = String(toPercent(rect.w));
    dom.settingCamH.value = String(toPercent(rect.h));
    syncBackendModelFields();
    drawCameraPreview();
  }

  function drawCameraPreview() {
    const canvas = dom.cameraCanvas;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const w = canvas.width;
    const h = canvas.height;
    ctx.clearRect(0, 0, w, h);

    // Background frame
    ctx.fillStyle = "#0b0e0f";
    ctx.fillRect(0, 0, w, h);

    // Subtle center crosshair
    ctx.strokeStyle = "#273036";
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(w / 2, 0);
    ctx.lineTo(w / 2, h);
    ctx.moveTo(0, h / 2);
    ctx.lineTo(w, h / 2);
    ctx.stroke();

    const xPct = Number(dom.settingCamX.value) || 0;
    const yPct = Number(dom.settingCamY.value) || 0;
    const wPct = Number(dom.settingCamW.value) || 0;
    const hPct = Number(dom.settingCamH.value) || 0;

    const rx = (xPct / 100) * w;
    const ry = (yPct / 100) * h;
    const rw = (wPct / 100) * w;
    const rh = (hPct / 100) * h;

    const outOfBounds = xPct < 0 || yPct < 0 || wPct <= 0 || hPct <= 0 || xPct + wPct > 100.01 || yPct + hPct > 100.01;
    ctx.fillStyle = outOfBounds ? "rgba(224, 82, 82, 0.2)" : "rgba(83, 252, 24, 0.16)";
    ctx.fillRect(rx, ry, rw, rh);

    ctx.strokeStyle = outOfBounds ? "#e05252" : "#53fc18";
    ctx.lineWidth = 2;
    ctx.strokeRect(rx + 1, ry + 1, Math.max(0, rw - 2), Math.max(0, rh - 2));
  }

  async function handleSaveSettings(ev) {
    ev.preventDefault();
    dom.settingsFeedback.hidden = true;
    dom.settingsError.hidden = true;

    const payload = {
      channel: dom.settingChannel.value.trim(),
      poll_interval_sec: Number(dom.settingPoll.value),
      analysis_backend: dom.settingBackend.value,
      agy_model: dom.settingAgyModel.value.trim(),
      gemini_model: dom.settingModel.value.trim(),
      full_hd_download: Boolean(dom.settingFullHd.checked),
      min_clip_sec: Number(dom.settingMinClip.value),
      max_clip_sec: Number(dom.settingMaxClip.value),
      default_layout: dom.settingLayout.value,
      camera_rect: {
        x: Number(dom.settingCamX.value) / 100,
        y: Number(dom.settingCamY.value) / 100,
        w: Number(dom.settingCamW.value) / 100,
        h: Number(dom.settingCamH.value) / 100,
      },
    };

    dom.btnSaveSettings.disabled = true;
    dom.btnSaveSettings.textContent = "Kaydediliyor...";
    try {
      const saved = await apiRequest("/api/settings", {
        method: "PUT",
        body: payload,
      });
      state.settingsDirty = false;
      populateSettingsForm(saved);
      refreshStatus();
      dom.settingsFeedback.className = "feedback-bar feedback-success";
      dom.settingsFeedback.textContent = "Ayarlar kaydedildi.";
      dom.settingsFeedback.hidden = false;
    } catch (err) {
      dom.settingsFeedback.className = "feedback-bar feedback-error";
      dom.settingsFeedback.textContent = err.message;
      dom.settingsFeedback.hidden = false;
    } finally {
      dom.btnSaveSettings.disabled = false;
      dom.btnSaveSettings.textContent = "Ayarları kaydet";
    }
  }

  // ---- SSE & Periodic Sync ----

  function connectEvents() {
    if (typeof EventSource === "undefined") {
      return;
    }
    const es = new EventSource("/api/events");
    state.eventSource = es;

    es.addEventListener("progress", function (ev) {
      try {
        const data = JSON.parse(ev.data);
        applyProgressEvent(data);
      } catch (_e) {
        // ignore malformed event
      }
    });

    es.addEventListener("recut", function (ev) {
      try {
        const data = JSON.parse(ev.data);
        if (data && data.clip_id !== undefined) {
          applyRecutStateToClip(data.clip_id, data);
        }
      } catch (_e) {
        // ignore
      }
    });

    es.addEventListener("recut_done", function (ev) {
      try {
        const data = JSON.parse(ev.data);
        if (data && data.clip) {
          applyRecutDone(data.clip);
        }
      } catch (_e) {
        // ignore
      }
    });

    es.addEventListener("scan", function () {
      refreshRecordings();
    });

    es.onopen = function () {
      refreshStatus();
    };

    es.onerror = function () {
      updateLiveIndicator(null, false);
    };
  }

  function startPeriodicSync() {
    window.setInterval(function () {
      refreshStatus();
      if (state.activeTab === "klipler") {
        refreshClips();
      } else if (state.activeTab === "yayinlar") {
        refreshRecordings();
      }
    }, 8000);
  }

  // ---- Init ----

  function init() {
    dom.clipsFilter.addEventListener("change", function () {
      state.selectedRecordingFilter = dom.clipsFilter.value;
      renderClips();
    });

    dom.btnScanNow.addEventListener("click", handleScanNow);
    dom.settingsForm.addEventListener("submit", handleSaveSettings);

    dom.settingsForm.addEventListener("input", function () {
      state.settingsDirty = true;
      drawCameraPreview();
    });
    dom.settingsForm.addEventListener("change", function () {
      state.settingsDirty = true;
      syncBackendModelFields();
      drawCameraPreview();
    });

    dom.btnDeleteCancel.addEventListener("click", closeDeleteDialog);
    dom.btnDeleteConfirm.addEventListener("click", confirmDeleteClip);
    dom.deleteDialog.addEventListener("cancel", function (ev) {
      ev.preventDefault();
      closeDeleteDialog();
    });

    window.addEventListener("hashchange", function () {
      activateTab(parseRouteFromHash());
    });

    if (!window.location.hash) {
      window.location.hash = "#/klipler";
    }

    refreshStatus();
    activateTab(parseRouteFromHash());
    connectEvents();
    startPeriodicSync();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
