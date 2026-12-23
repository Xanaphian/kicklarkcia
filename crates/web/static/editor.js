import {
  clipDownloadUrl,
  clipSourceDownloadUrl,
  clipSourceUrl,
  clipStripUrl,
  clipVideoUrl,
  deleteClip,
  getClip,
  prepareClipSource,
  recutClip,
} from "./api.js";
import {
  el,
  formatClipTime,
  formatHMS,
  formatHMSTenths,
  makeButton,
  setButtonBusy,
} from "./format.js";
import { createIcon } from "./icons.js";

const MIN_CLIP_LEN_SEC = 1.0;
const FRAME_STEP_SEC = 1 / 25;

const STRIP_FRAMES = 24;

/** Draws undistorted 16:9 frames across the track, each picked by its position in time. */
function drawFilmstrip(canvas, img) {
  const { width, height } = canvas.getBoundingClientRect();
  if (!img.naturalWidth || width < 1 || height < 1) return;
  const scale = window.devicePixelRatio || 1;
  canvas.width = Math.round(width * scale);
  canvas.height = Math.round(height * scale);
  const g = canvas.getContext("2d");
  const srcW = img.naturalWidth / STRIP_FRAMES;
  const tileW = (canvas.height * srcW) / img.naturalHeight;
  for (let x = 0; x < canvas.width; x += tileW) {
    const at = Math.min(0.999, (x + tileW / 2) / canvas.width);
    const frame = Math.floor(at * STRIP_FRAMES);
    g.drawImage(img, frame * srcW, 0, srcW, img.naturalHeight, x, 0, tileW, canvas.height);
  }
}

export function createEditorView(ctx, clipId) {
  const container = el("div", "editor-view");

  let destroyed = false;
  let clip = ctx.state.clips.find((c) => c.id === clipId) || null;
  let loadError = null;
  let loading = !clip;

  // Draft values (preserved across source swap!)
  let draftStart = clip ? clip.start_sec : 0;
  let draftEnd = clip ? clip.end_sec : 10;
  let draftTitle = clip ? clip.title : "";
  let draftLayout = clip ? clip.layout : "wide";
  let stripObserver = null;
  let draftFocusX = clip ? clip.focus_x : 0.5;

  // Source coordinate bounds (stream seconds)
  let sourceStart = 0;
  let sourceEnd = 10;
  let usingFallbackVideo = false;
  let currentSrcKey = "";

  // Playback & interaction state
  let videoEl = null;
  let rafId = null;
  let playbackStartedInsideRange = false;
  let activeDrag = null; // null | "scrub" | "start" | "end"
  let confirmDelete = false;
  let deleteBusy = false;
  let recutState = clip ? clip.recut || null : null;
  let prepareState = clip ? clip.prepare || null : null;
  let prepareRequestedOnOpen = false;
  let expandBusy = false;

  // Live DOM refs updated without full re-render during playback/scrub
  const refs = {};

  function syncSourceBoundsFromClip(c) {
    if (
      c &&
      c.section_start_sec !== null &&
      c.section_start_sec !== undefined &&
      c.section_end_sec !== null &&
      c.section_end_sec !== undefined &&
      c.section_end_sec > c.section_start_sec
    ) {
      sourceStart = c.section_start_sec;
      sourceEnd = c.section_end_sec;
      usingFallbackVideo = false;
    } else if (c) {
      sourceStart = c.start_sec;
      sourceEnd = c.end_sec;
      usingFallbackVideo = true;
    }
  }

  function resetDraftFromClip(c) {
    draftStart = c.start_sec;
    draftEnd = c.end_sec;
    draftTitle = c.title || "";
    draftLayout = c.layout || "wide";
    draftFocusX = Number.isFinite(c.focus_x) ? c.focus_x : 0.5;
  }

  function isDirty() {
    if (!clip) return false;
    const titleChanged = draftTitle.trim() !== (clip.title || "").trim();
    const startChanged = Math.abs(draftStart - clip.start_sec) > 0.01;
    const endChanged = Math.abs(draftEnd - clip.end_sec) > 0.01;
    const layoutChanged = draftLayout !== clip.layout;
    const focusChanged =
      draftLayout === "larkcia" &&
      Math.abs(draftFocusX - (clip.focus_x ?? 0.5)) > 0.005;
    return (
      titleChanged || startChanged || endChanged || layoutChanged || focusChanged
    );
  }

  function currentStreamTime() {
    if (!videoEl || !Number.isFinite(videoEl.currentTime)) return draftStart;
    return sourceStart + videoEl.currentTime;
  }

  function seekToStreamTime(streamSec) {
    if (!videoEl) return;
    const maxOffset =
      Number.isFinite(videoEl.duration) && videoEl.duration > 0
        ? videoEl.duration
        : Math.max(0, sourceEnd - sourceStart);
    const offset = Math.max(0, Math.min(maxOffset, streamSec - sourceStart));
    try {
      videoEl.currentTime = offset;
    } catch {
      // ignore if metadata not yet loaded
    }
    playbackStartedInsideRange =
      streamSec >= draftStart - 0.15 && streamSec < draftEnd - 0.05;
    updatePlayheadAndTimeUI();
  }

  /** The clip list can arrive after the editor opened (page refresh), so this is re-run. */
  function updateNeighborsUI() {
    if (!refs.prevBtn) return;
    const { index, total, prevId, nextId } = getNeighbors();
    refs.position.textContent = index >= 0 ? `${index + 1} / ${total}` : "";
    refs.prevBtn.disabled = !prevId;
    refs.nextBtn.disabled = !nextId;
  }

  function getNeighbors() {
    const order =
      ctx.state.clipOrder.length > 0
        ? ctx.state.clipOrder
        : ctx.state.clips
            .slice()
            .sort(
              (a, b) =>
                (b.recording_published_at || 0) - (a.recording_published_at || 0) ||
                b.recording_id - a.recording_id ||
                b.score - a.score ||
                a.start_sec - b.start_sec
            )
            .map((c) => c.id);
    const idx = order.indexOf(clipId);
    return {
      index: idx,
      total: order.length,
      prevId: idx > 0 ? order[idx - 1] : null,
      nextId: idx >= 0 && idx < order.length - 1 ? order[idx + 1] : null,
    };
  }

  async function initLoad() {
    if (clip) {
      syncSourceBoundsFromClip(clip);
      resetDraftFromClip(clip);
      renderAll();
      maybePrepareOldClip();
    } else {
      renderAll();
    }

    try {
      const fresh = await getClip(clipId);
      if (destroyed) return;
      const hadClip = Boolean(clip);
      const dirtyBefore = hadClip && isDirty();
      clip = fresh;
      recutState = fresh.recut || recutState;
      prepareState = fresh.prepare || prepareState;
      loading = false;
      loadError = null;
      syncSourceBoundsFromClip(clip);
      if (!dirtyBefore) {
        resetDraftFromClip(clip);
      }
      renderAll();
      maybePrepareOldClip();
    } catch (err) {
      if (destroyed) return;
      loading = false;
      loadError = err.message || "Klip bilgileri yüklenemedi.";
      renderAll();
    }
  }

  async function maybePrepareOldClip() {
    if (!clip || clip.source_ready || prepareRequestedOnOpen) return;
    prepareRequestedOnOpen = true;
    try {
      const res = await prepareClipSource(clip.id);
      if (destroyed) return;
      if (res && res.state === "ready") {
        if (res.clip) {
          applyPreparedClip(res.clip);
        }
      } else if (res) {
        prepareState = res;
        updatePrepareNoteUI();
      }
    } catch (err) {
      if (destroyed) return;
      prepareState = {
        clip_id: clip.id,
        state: "failed",
        percent: 0,
        message: err.message || "Kaynak hazırlanamadı.",
      };
      updatePrepareNoteUI();
    }
  }

  function applyPreparedClip(updatedClip) {
    if (!clip || updatedClip.id !== clip.id) return;
    const prevStreamPos = currentStreamTime();
    const wasPlaying = videoEl ? !videoEl.paused : false;

    clip = {
      ...clip,
      ...updatedClip,
      source_ready: true,
    };
    prepareState = null;
    expandBusy = false;
    syncSourceBoundsFromClip(clip);

    // Swap video & strip smoothly without losing playback position or unsaved draft edits!
    if (videoEl) {
      const newSrc = clipSourceUrl(clip);
      currentSrcKey = newSrc;
      const onLoaded = () => {
        videoEl.removeEventListener("loadedmetadata", onLoaded);
        if (destroyed) return;
        seekToStreamTime(prevStreamPos);
        if (wasPlaying) {
          videoEl.play().catch(() => {});
        }
      };
      videoEl.addEventListener("loadedmetadata", onLoaded);
      videoEl.src = newSrc;
      videoEl.load();
    }

    if (refs.stripImg) {
      refs.stripImg.src = clipStripUrl(clip);
    }

    rebuildRuler();
    updateTimelineUI();
    updatePrepareNoteUI();
    updateExpandButtonVisibility();
    updateUnsavedAndActionsUI();
  }

  function renderAll() {
    if (destroyed) return;
    stopRaf();
    container.replaceChildren();

    if (loading) {
      container.appendChild(buildLoadingSkeleton());
      return;
    }

    if (loadError || !clip) {
      const box = el("div", "state-box");
      box.appendChild(createIcon("alert", "icon icon-lg"));
      box.appendChild(el("h1", "state-title", "Klip açılamadı"));
      box.appendChild(
        el("p", "state-desc", loadError || "İstenen klip bulunamadı.")
      );
      box.appendChild(
        makeButton({
          variant: "secondary",
          label: "Kliplere dön",
          icon: "back",
          onClick: () => ctx.navigate("#/klipler"),
        })
      );
      container.appendChild(box);
      return;
    }

    // Top bar above editor: back + position + prev/next
    const topbar = el("div", "editor-topbar");
    const backBtn = makeButton({
      variant: "quiet",
      label: "Klipler",
      icon: "back",
      onClick: () => ctx.navigate("#/klipler"),
    });
    topbar.appendChild(backBtn);

    const navRight = el("div", "editor-nav-right");
    const position = el("span", "editor-position");
    navRight.appendChild(position);
    const prevBtn = makeButton({
      variant: "quiet",
      icon: "previous",
      iconOnly: true,
      ariaLabel: "Önceki klip (P)",
      onClick: () => {
        const { prevId } = getNeighbors();
        if (prevId) ctx.navigate(`#/klip/${prevId}`);
      },
    });
    prevBtn.title = "Önceki klip (P)";

    const nextBtn = makeButton({
      variant: "quiet",
      icon: "next",
      iconOnly: true,
      ariaLabel: "Sonraki klip (N)",
      onClick: () => {
        const { nextId } = getNeighbors();
        if (nextId) ctx.navigate(`#/klip/${nextId}`);
      },
    });
    nextBtn.title = "Sonraki klip (N)";

    navRight.append(prevBtn, nextBtn);
    Object.assign(refs, { position, prevBtn, nextBtn });
    updateNeighborsUI();
    topbar.appendChild(navRight);
    container.appendChild(topbar);

    // Main editor grid: player left, 340px side column right, full-width timeline below
    const grid = el("div", "editor-grid");

    // 1. Player stage
    const stage = el("div", "editor-stage");
    const playerShell = el("div", "player-shell");

    videoEl = document.createElement("video");
    videoEl.className = "player-video";
    videoEl.playsInline = true;
    videoEl.preload = "auto";
    const initialSrc = usingFallbackVideo
      ? clipVideoUrl(clip)
      : clipSourceUrl(clip);
    currentSrcKey = initialSrc;
    videoEl.src = initialSrc;

    // Start paused at clip start
    videoEl.addEventListener("loadedmetadata", () => {
      if (destroyed) return;
      if (
        usingFallbackVideo &&
        Number.isFinite(videoEl.duration) &&
        videoEl.duration > 0
      ) {
        sourceEnd = sourceStart + videoEl.duration;
      }
      seekToStreamTime(draftStart);
      rebuildRuler();
      updateTimelineUI();
    });

    videoEl.addEventListener("click", () => togglePlay());
    videoEl.addEventListener("play", () => {
      const cur = currentStreamTime();
      playbackStartedInsideRange =
        cur >= draftStart - 0.15 && cur < draftEnd - 0.05;
      updatePlayButtonUI();
      startRaf();
    });
    videoEl.addEventListener("pause", () => {
      updatePlayButtonUI();
      stopRaf();
      updatePlayheadAndTimeUI();
    });
    videoEl.addEventListener("ended", () => {
      updatePlayButtonUI();
      stopRaf();
      updatePlayheadAndTimeUI();
    });

    playerShell.appendChild(videoEl);

    // Custom player controls
    const controls = el("div", "player-controls");
    const playBtn = makeButton({
      variant: "quiet",
      icon: "play",
      iconOnly: true,
      ariaLabel: "Oynat / Duraklat (Boşluk)",
      onClick: () => togglePlay(),
    });
    refs.playBtn = playBtn;

    const timeWrap = el("div", "player-time");
    const timeCur = el("span", "player-time-cur", "00:00");
    const timeSep = el("span", "player-time-sep", " / ");
    const timeTotal = el(
      "span",
      "player-time-total",
      formatClipTime(Math.max(0, draftEnd - draftStart))
    );
    timeWrap.append(timeCur, timeSep, timeTotal);
    refs.timeCur = timeCur;
    refs.timeTotal = timeTotal;

    const restartBtn = makeButton({
      variant: "quiet",
      label: "Klibi baştan oynat",
      icon: "refresh",
      compact: true,
      onClick: () => playClipFromStart(),
    });

    const volWrap = el("div", "player-volume");
    const muteBtn = makeButton({
      variant: "quiet",
      icon: "volume",
      iconOnly: true,
      ariaLabel: "Sesi kapat / aç",
      onClick: () => {
        if (!videoEl) return;
        videoEl.muted = !videoEl.muted;
        updateVolumeUI();
      },
    });
    refs.muteBtn = muteBtn;

    const volSlider = document.createElement("input");
    volSlider.type = "range";
    volSlider.className = "volume-slider";
    volSlider.min = "0";
    volSlider.max = "1";
    volSlider.step = "0.05";
    volSlider.value = "1";
    volSlider.setAttribute("aria-label", "Ses seviyesi");
    volSlider.addEventListener("input", () => {
      if (!videoEl) return;
      const v = Number(volSlider.value);
      videoEl.volume = v;
      videoEl.muted = v === 0;
      updateVolumeUI();
    });
    refs.volSlider = volSlider;

    volWrap.append(muteBtn, volSlider);
    controls.append(playBtn, timeWrap, restartBtn, volWrap);
    playerShell.appendChild(controls);
    stage.appendChild(playerShell);
    grid.appendChild(stage);

    // 2. Side column (340 px on desktop)
    const side = el("aside", "editor-side");

    // Editable title
    const titleField = el("div", "side-field");
    const titleLabel = el("label", "field-label", "Başlık");
    titleLabel.htmlFor = "editor-title-input";
    const titleInput = el("textarea", "input title-input");
    titleInput.rows = 2;
    titleInput.id = "editor-title-input";
    titleInput.value = draftTitle;
    titleInput.placeholder = "Klip başlığı";
    titleInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") e.preventDefault();
    });
    titleInput.addEventListener("input", () => {
      if (/[\r\n]/.test(titleInput.value)) {
        titleInput.value = titleInput.value.replace(/\s*[\r\n]+\s*/g, " ");
      }
      draftTitle = titleInput.value;
      updateUnsavedAndActionsUI();
    });
    refs.titleInput = titleInput;
    titleField.append(titleLabel, titleInput);
    side.appendChild(titleField);

    // Score & chosen duration
    const facts = el("div", "side-facts");
    const scoreFact = el("div", "side-fact");
    scoreFact.append(
      el("span", "side-fact-label", "Puan"),
      el("span", "side-fact-val", String(clip.score))
    );
    const durFact = el("div", "side-fact");
    const durVal = el(
      "span",
      "side-fact-val",
      formatClipTime(Math.max(0, draftEnd - draftStart))
    );
    refs.sideDuration = durVal;
    durFact.append(el("span", "side-fact-label", "Süre"), durVal);
    facts.append(scoreFact, durFact);
    side.appendChild(facts);

    // Reason (always via textContent)
    if (clip.reason) {
      side.appendChild(el("p", "side-reason", clip.reason));
    }

    // Unsaved changes bar (hidden when clean & not recutting)
    const unsavedBar = el("div", "unsaved-bar");
    unsavedBar.hidden = true;
    refs.unsavedBar = unsavedBar;
    side.appendChild(unsavedBar);

    // Primary/Secondary downloads + quiet delete
    const actions = el("div", "side-actions");
    const dlClipLink = el("a", "btn btn-primary");
    dlClipLink.href = clipDownloadUrl(clip);
    dlClipLink.setAttribute("download", "");
    dlClipLink.append(createIcon("download"), el("span", "btn-label", "Klibi indir"));
    dlClipLink.addEventListener("click", (e) => ctx.downloadClip(e, clip));
    refs.dlClipLink = dlClipLink;

    const dlSourceLink = el("a", "btn btn-secondary");
    dlSourceLink.href = clipSourceDownloadUrl(clip);
    dlSourceLink.setAttribute("download", "");
    dlSourceLink.append(createIcon("download"), el("span", "btn-label", "Paylı indir"));
    refs.dlSourceLink = dlSourceLink;

    const deleteSlot = el("div", "delete-slot");
    refs.deleteSlot = deleteSlot;
    renderDeleteSlot();

    actions.append(dlClipLink, dlSourceLink, deleteSlot);
    side.appendChild(actions);

    // Closed disclosure: Dikey düzen seçenekleri
    const verticalDetails = el("details", "disclosure");
    const verticalSummary = el("summary", null, "Dikey düzen seçenekleri");
    verticalDetails.appendChild(verticalSummary);

    const verticalBody = el("div", "disclosure-body");
    const layoutField = el("div", "side-field");
    const layoutLabel = el("label", "field-label", "Düzen");
    layoutLabel.htmlFor = "editor-layout-select";
    const layoutSelect = el("select", "select");
    layoutSelect.id = "editor-layout-select";
    const layoutOptions = [
      ["wide", "Geniş (16:9 orijinal)"],
      ["larkcia", "Dikey — siyah zemin ve başlık (larkcia)"],
      ["blur", "Dikey — bulanık arka plan (blur)"],
      ["split", "Dikey — bölünmüş ekran (split)"],
    ];
    for (const [val, txt] of layoutOptions) {
      const opt = el("option", null, txt);
      opt.value = val;
      layoutSelect.appendChild(opt);
    }
    layoutSelect.value = draftLayout;
    refs.layoutSelect = layoutSelect;
    layoutField.append(layoutLabel, layoutSelect);

    // Focus slider (Kadraj (sol - sağ))
    const focusField = el("div", "side-field");
    const focusHead = el("div", "recut-progress-label");
    const focusLabel = el("label", "field-label", "Kadraj (sol - sağ)");
    focusLabel.htmlFor = "editor-focus-slider";
    const focusValSpan = el(
      "span",
      "tabular",
      `${Math.round(draftFocusX * 100)}%`
    );
    focusHead.append(focusLabel, focusValSpan);

    const focusSlider = document.createElement("input");
    focusSlider.type = "range";
    focusSlider.id = "editor-focus-slider";
    focusSlider.min = "0";
    focusSlider.max = "1";
    focusSlider.step = "0.01";
    focusSlider.value = String(draftFocusX);
    focusSlider.addEventListener("input", () => {
      draftFocusX = Number(focusSlider.value);
      focusValSpan.textContent = `${Math.round(draftFocusX * 100)}%`;
      updateUnsavedAndActionsUI();
    });
    refs.focusField = focusField;
    refs.focusSlider = focusSlider;
    refs.focusValSpan = focusValSpan;
    focusField.append(focusHead, focusSlider);
    focusField.hidden = draftLayout !== "larkcia";

    layoutSelect.addEventListener("change", () => {
      draftLayout = layoutSelect.value;
      focusField.hidden = draftLayout !== "larkcia";
      updateUnsavedAndActionsUI();
    });

    verticalBody.append(layoutField, focusField);
    verticalDetails.appendChild(verticalBody);
    side.appendChild(verticalDetails);

    grid.appendChild(side);

    // 3. Full-width timeline section below
    const tlSection = el("section", "timeline-section");
    tlSection.setAttribute("aria-label", "Zaman çizgisi");

    // Prepare progress / error banner directly above timeline
    const prepareNote = el("div", "prepare-strip-note");
    prepareNote.hidden = true;
    refs.prepareNote = prepareNote;
    tlSection.appendChild(prepareNote);

    // Time ruler
    const ruler = el("div", "timeline-ruler");
    refs.ruler = ruler;
    tlSection.appendChild(ruler);

    // Filmstrip track (72 px)
    const track = el("div", "timeline-track");
    refs.track = track;

    const stripCanvas = el("canvas", "timeline-strip-img");
    stripCanvas.setAttribute("aria-hidden", "true");
    const stripImg = new Image();
    const drawStrip = () => drawFilmstrip(stripCanvas, stripImg);
    stripImg.addEventListener("load", drawStrip);
    if (stripObserver) stripObserver.disconnect();
    stripObserver = new ResizeObserver(drawStrip);
    stripObserver.observe(stripCanvas);
    stripImg.src = clipStripUrl(clip);
    refs.stripImg = stripImg;
    track.appendChild(stripCanvas);

    // Left & right dimmed margins with actual-second labels
    const dimLeft = el("div", "timeline-dim timeline-dim-left");
    const dimLeftLabel = el("span", "timeline-margin-label");
    dimLeft.appendChild(dimLeftLabel);
    refs.dimLeft = dimLeft;
    refs.dimLeftLabel = dimLeftLabel;

    const dimRight = el("div", "timeline-dim timeline-dim-right");
    const dimRightLabel = el("span", "timeline-margin-label");
    dimRight.appendChild(dimRightLabel);
    refs.dimRight = dimRight;
    refs.dimRightLabel = dimRightLabel;

    // Accent selection box
    const selection = el("div", "timeline-selection");
    refs.selection = selection;

    // Start & end handles (14 px visual, 44 px hit area, role=slider)
    const startHandle = buildHandle("start", "Klip başlangıcı");
    const endHandle = buildHandle("end", "Klip bitişi");
    refs.startHandle = startHandle;
    refs.endHandle = endHandle;

    // White playhead line
    const playhead = el("div", "timeline-playhead");
    refs.playhead = playhead;

    track.append(dimLeft, dimRight, selection, startHandle, endHandle, playhead);

    // Pointer capture scrubbing on strip
    track.addEventListener("pointerdown", (e) => {
      if (e.target.closest(".timeline-handle")) return;
      e.preventDefault();
      activeDrag = "scrub";
      track.setPointerCapture(e.pointerId);
      const t = clientXToStreamTime(e.clientX);
      seekToStreamTime(t);
    });
    track.addEventListener("pointermove", (e) => {
      if (activeDrag !== "scrub") return;
      const t = clientXToStreamTime(e.clientX);
      seekToStreamTime(t);
    });
    const endScrub = (e) => {
      if (activeDrag !== "scrub") return;
      activeDrag = null;
      if (track.hasPointerCapture(e.pointerId)) {
        track.releasePointerCapture(e.pointerId);
      }
    };
    track.addEventListener("pointerup", endScrub);
    track.addEventListener("pointercancel", endScrub);

    tlSection.appendChild(track);

    // Under-timeline controls: Buradan başlat / Burada bitir + nudges + 30 sn daha getir
    const toolbar = el("div", "timeline-toolbar");

    const setGroup = el("div", "timeline-set-group");
    const setInBtn = makeButton({
      variant: "secondary",
      label: "Buradan başlat",
      icon: "set-in",
      onClick: () => setStartToPlayhead(),
    });
    const setOutBtn = makeButton({
      variant: "secondary",
      label: "Burada bitir",
      icon: "set-out",
      onClick: () => setEndToPlayhead(),
    });
    const expandBtn = makeButton({
      variant: "quiet",
      label: "30 sn daha getir",
      icon: "refresh",
      onClick: () => handleExpandSource(),
    });
    expandBtn.hidden = true;
    refs.expandBtn = expandBtn;
    setGroup.append(setInBtn, setOutBtn, expandBtn);

    const nudgeGroups = el("div", "nudge-groups");
    nudgeGroups.append(
      buildNudgeGroup("Başlangıç", "start"),
      buildNudgeGroup("Bitiş", "end")
    );

    toolbar.append(setGroup, nudgeGroups);
    tlSection.appendChild(toolbar);

    // Quiet "Kısayollar" disclosure
    const shortcutsDetails = el("details", "disclosure shortcuts");
    shortcutsDetails.appendChild(el("summary", null, "Kısayollar"));
    const shortcutsBody = el("div", "disclosure-body");
    const shortcutsGrid = el("div", "shortcuts-list");
    const shortcutItems = [
      ["Boşluk", "Oynat / duraklat"],
      ["← / →", "1 sn geri / ileri"],
      ["Shift + ← / →", "Tek kare geri / ileri"],
      ["I", "Buradan başlat"],
      ["O", "Burada bitir"],
      ["N / P", "Sonraki / önceki klip"],
      ["Esc", "Kliplere dön"],
    ];
    for (const [key, desc] of shortcutItems) {
      const row = el("div", "shortcut-row");
      row.append(el("span", "shortcut-key", key), el("span", null, desc));
      shortcutsGrid.appendChild(row);
    }
    shortcutsBody.appendChild(shortcutsGrid);
    shortcutsDetails.appendChild(shortcutsBody);
    tlSection.appendChild(shortcutsDetails);

    grid.appendChild(tlSection);
    container.appendChild(grid);

    rebuildRuler();
    updateTimelineUI();
    updatePlayheadAndTimeUI();
    updatePrepareNoteUI();
    updateUnsavedAndActionsUI();
    updateExpandButtonVisibility();
  }

  function buildHandle(which, ariaLabel) {
    const handle = el("div", `timeline-handle timeline-handle-${which}`);
    handle.setAttribute("role", "slider");
    handle.setAttribute("tabindex", "0");
    handle.setAttribute("aria-label", ariaLabel);

    const grip = el("span", "handle-grip");
    grip.setAttribute("aria-hidden", "true");
    const bubble = el("span", "timeline-bubble");
    if (which === "start") refs.startBubble = bubble;
    else refs.endBubble = bubble;

    handle.append(grip, bubble);

    handle.addEventListener("pointerdown", (e) => {
      e.preventDefault();
      e.stopPropagation();
      activeDrag = which;
      handle.setPointerCapture(e.pointerId);
      bubble.classList.add("is-visible");
      if (videoEl && !videoEl.paused) {
        videoEl.pause();
      }
      applyHandlePointer(which, e.clientX);
    });

    handle.addEventListener("pointermove", (e) => {
      if (activeDrag !== which) return;
      applyHandlePointer(which, e.clientX);
    });

    const stopDrag = (e) => {
      if (activeDrag !== which) return;
      activeDrag = null;
      bubble.classList.remove("is-visible");
      if (handle.hasPointerCapture(e.pointerId)) {
        handle.releasePointerCapture(e.pointerId);
      }
    };
    handle.addEventListener("pointerup", stopDrag);
    handle.addEventListener("pointercancel", stopDrag);

    // Accessible keyboard control directly on slider handle
    handle.addEventListener("keydown", (e) => {
      const step = e.shiftKey ? FRAME_STEP_SEC : 1.0;
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        e.stopPropagation();
        nudgeBound(which, -step);
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        e.stopPropagation();
        nudgeBound(which, step);
      }
    });

    return handle;
  }

  function buildNudgeGroup(labelText, which) {
    const group = el("div", "nudge-group");
    group.appendChild(el("span", "nudge-label", labelText));
    const timeSpan = el(
      "span",
      "nudge-time",
      formatHMSTenths(which === "start" ? draftStart : draftEnd)
    );
    if (which === "start") refs.startTimeText = timeSpan;
    else refs.endTimeText = timeSpan;
    group.appendChild(timeSpan);

    const buttons = [
      ["−1 sn", -1.0, `${labelText} 1 saniye geri`],
      ["−1 kare", -FRAME_STEP_SEC, `${labelText} 1 kare geri`],
      ["+1 kare", FRAME_STEP_SEC, `${labelText} 1 kare ileri`],
      ["+1 sn", 1.0, `${labelText} 1 saniye ileri`],
    ];
    for (const [txt, delta, aria] of buttons) {
      const btn = makeButton({
        variant: "quiet",
        label: txt,
        compact: true,
        ariaLabel: aria,
        onClick: () => nudgeBound(which, delta),
      });
      group.appendChild(btn);
    }
    return group;
  }

  function clientXToStreamTime(clientX) {
    if (!refs.track) return draftStart;
    const rect = refs.track.getBoundingClientRect();
    if (rect.width <= 0) return draftStart;
    const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    return sourceStart + ratio * Math.max(0.1, sourceEnd - sourceStart);
  }

  function applyHandlePointer(which, clientX) {
    const t = clientXToStreamTime(clientX);
    if (which === "start") {
      draftStart = Math.max(sourceStart, Math.min(draftEnd - MIN_CLIP_LEN_SEC, t));
      seekToStreamTime(draftStart);
    } else {
      draftEnd = Math.min(sourceEnd, Math.max(draftStart + MIN_CLIP_LEN_SEC, t));
      seekToStreamTime(draftEnd);
    }
    updateTimelineUI();
    updateUnsavedAndActionsUI();
    updateExpandButtonVisibility();
  }

  function nudgeBound(which, delta) {
    if (which === "start") {
      draftStart = Math.max(
        sourceStart,
        Math.min(draftEnd - MIN_CLIP_LEN_SEC, draftStart + delta)
      );
      seekToStreamTime(draftStart);
    } else {
      draftEnd = Math.min(
        sourceEnd,
        Math.max(draftStart + MIN_CLIP_LEN_SEC, draftEnd + delta)
      );
      seekToStreamTime(draftEnd);
    }
    updateTimelineUI();
    updateUnsavedAndActionsUI();
    updateExpandButtonVisibility();
  }

  function setStartToPlayhead() {
    const t = currentStreamTime();
    if (t > draftEnd - MIN_CLIP_LEN_SEC) {
      const maxEnd = sourceEnd;
      draftEnd = Math.min(maxEnd, t + MIN_CLIP_LEN_SEC);
      draftStart = Math.max(sourceStart, draftEnd - MIN_CLIP_LEN_SEC);
    } else {
      draftStart = Math.max(sourceStart, t);
    }
    updateTimelineUI();
    updateUnsavedAndActionsUI();
    updateExpandButtonVisibility();
  }

  function setEndToPlayhead() {
    const t = currentStreamTime();
    if (t < draftStart + MIN_CLIP_LEN_SEC) {
      draftStart = Math.max(sourceStart, t - MIN_CLIP_LEN_SEC);
      draftEnd = Math.min(sourceEnd, draftStart + MIN_CLIP_LEN_SEC);
    } else {
      draftEnd = Math.min(sourceEnd, t);
    }
    updateTimelineUI();
    updateUnsavedAndActionsUI();
    updateExpandButtonVisibility();
  }

  function rebuildRuler() {
    if (!refs.ruler) return;
    refs.ruler.replaceChildren();
    const span = Math.max(0.1, sourceEnd - sourceStart);
    const tickCount = window.matchMedia("(max-width: 720px)").matches ? 2 : 5;
    for (let i = 0; i <= tickCount; i++) {
      const ratio = i / tickCount;
      const t = sourceStart + ratio * span;
      const tick = el("span", "ruler-tick", formatHMS(t));
      tick.style.left = `${(ratio * 100).toFixed(2)}%`;
      if (i === 0) tick.classList.add("is-start");
      if (i === tickCount) tick.classList.add("is-end");
      refs.ruler.appendChild(tick);
    }
  }

  function updateTimelineUI() {
    const span = Math.max(0.1, sourceEnd - sourceStart);
    const leftPct = Math.max(
      0,
      Math.min(100, ((draftStart - sourceStart) / span) * 100)
    );
    const rightPct = Math.max(
      leftPct,
      Math.min(100, ((draftEnd - sourceStart) / span) * 100)
    );

    if (refs.dimLeft) {
      refs.dimLeft.style.width = `${leftPct.toFixed(3)}%`;
      const beforeSec = Math.round(Math.max(0, draftStart - sourceStart));
      refs.dimLeftLabel.textContent =
        beforeSec >= 1 && leftPct >= 9 ? `${beforeSec} sn öncesi` : "";
    }
    if (refs.dimRight) {
      refs.dimRight.style.width = `${(100 - rightPct).toFixed(3)}%`;
      const afterSec = Math.round(Math.max(0, sourceEnd - draftEnd));
      refs.dimRightLabel.textContent =
        afterSec >= 1 && 100 - rightPct >= 9 ? `${afterSec} sn sonrası` : "";
    }
    if (refs.selection) {
      refs.selection.style.left = `${leftPct.toFixed(3)}%`;
      refs.selection.style.width = `${Math.max(0, rightPct - leftPct).toFixed(3)}%`;
    }
    if (refs.startHandle) {
      refs.startHandle.style.left = `${leftPct.toFixed(3)}%`;
      refs.startHandle.setAttribute("aria-valuemin", sourceStart.toFixed(2));
      refs.startHandle.setAttribute(
        "aria-valuemax",
        (draftEnd - MIN_CLIP_LEN_SEC).toFixed(2)
      );
      refs.startHandle.setAttribute("aria-valuenow", draftStart.toFixed(2));
      refs.startHandle.setAttribute("aria-valuetext", formatHMSTenths(draftStart));
    }
    if (refs.endHandle) {
      refs.endHandle.style.left = `${rightPct.toFixed(3)}%`;
      refs.endHandle.setAttribute(
        "aria-valuemin",
        (draftStart + MIN_CLIP_LEN_SEC).toFixed(2)
      );
      refs.endHandle.setAttribute("aria-valuemax", sourceEnd.toFixed(2));
      refs.endHandle.setAttribute("aria-valuenow", draftEnd.toFixed(2));
      refs.endHandle.setAttribute("aria-valuetext", formatHMSTenths(draftEnd));
    }
    if (refs.startBubble) {
      refs.startBubble.textContent = formatHMSTenths(draftStart);
    }
    if (refs.endBubble) {
      refs.endBubble.textContent = formatHMSTenths(draftEnd);
    }
    if (refs.startTimeText) {
      refs.startTimeText.textContent = formatHMSTenths(draftStart);
    }
    if (refs.endTimeText) {
      refs.endTimeText.textContent = formatHMSTenths(draftEnd);
    }

    const chosenDur = Math.max(0, draftEnd - draftStart);
    if (refs.sideDuration) {
      refs.sideDuration.textContent = formatClipTime(chosenDur);
    }
    if (refs.timeTotal) {
      refs.timeTotal.textContent = formatClipTime(chosenDur);
    }
    updatePlayheadAndTimeUI();
  }

  function updatePlayheadAndTimeUI() {
    const streamPos = currentStreamTime();
    const span = Math.max(0.1, sourceEnd - sourceStart);
    const pct = Math.max(0, Math.min(100, ((streamPos - sourceStart) / span) * 100));
    if (refs.playhead) {
      refs.playhead.style.left = `${pct.toFixed(3)}%`;
    }
    if (refs.timeCur) {
      const relToClip = Math.max(0, streamPos - draftStart);
      refs.timeCur.textContent = formatClipTime(relToClip);
    }
  }

  function startRaf() {
    if (rafId !== null) return;
    const step = () => {
      if (destroyed || !videoEl || videoEl.paused) {
        rafId = null;
        return;
      }
      const cur = currentStreamTime();
      // While playing within the selected range, stop cleanly at draftEnd;
      // if playback started in the margin, let it play freely.
      if (playbackStartedInsideRange && cur >= draftEnd) {
        videoEl.pause();
        seekToStreamTime(draftEnd);
        rafId = null;
        return;
      }
      updatePlayheadAndTimeUI();
      rafId = requestAnimationFrame(step);
    };
    rafId = requestAnimationFrame(step);
  }

  function stopRaf() {
    if (rafId !== null) {
      cancelAnimationFrame(rafId);
      rafId = null;
    }
  }

  function togglePlay() {
    if (!videoEl) return;
    if (videoEl.paused) {
      const cur = currentStreamTime();
      if (Math.abs(cur - draftEnd) < 0.08) {
        seekToStreamTime(draftStart);
      }
      videoEl.play().catch(() => {});
    } else {
      videoEl.pause();
    }
  }

  function playClipFromStart() {
    if (!videoEl) return;
    seekToStreamTime(draftStart);
    playbackStartedInsideRange = true;
    videoEl.play().catch(() => {});
  }

  function updatePlayButtonUI() {
    if (!refs.playBtn || !videoEl) return;
    refs.playBtn.replaceChildren(
      createIcon(videoEl.paused ? "play" : "pause")
    );
  }

  function updateVolumeUI() {
    if (!refs.muteBtn || !videoEl) return;
    const muted = videoEl.muted || videoEl.volume === 0;
    refs.muteBtn.replaceChildren(createIcon(muted ? "volume-off" : "volume"));
    if (refs.volSlider) {
      refs.volSlider.value = muted ? "0" : String(videoEl.volume);
    }
  }

  function updateExpandButtonVisibility() {
    if (!refs.expandBtn || !clip) return;
    const atLeftEdge =
      draftStart <= sourceStart + 0.5 && sourceStart > 0.5;
    const videoDur = clip.video_duration_sec;
    const atRightEdge =
      draftEnd >= sourceEnd - 0.5 &&
      (!Number.isFinite(videoDur) || sourceEnd < videoDur - 0.5);
    const preparing = prepareState && prepareState.state === "preparing";
    refs.expandBtn.hidden = !(atLeftEdge || atRightEdge) || preparing;
    setButtonBusy(refs.expandBtn, expandBusy, "Getiriliyor…");
  }

  async function handleExpandSource() {
    if (!clip || expandBusy) return;
    expandBusy = true;
    updateExpandButtonVisibility();
    try {
      const res = await prepareClipSource(clip.id, {
        start_sec: draftStart,
        end_sec: draftEnd,
      });
      if (destroyed) return;
      if (res && res.state === "ready" && res.clip) {
        applyPreparedClip(res.clip);
      } else if (res) {
        prepareState = res;
        updatePrepareNoteUI();
      }
    } catch (err) {
      if (destroyed) return;
      expandBusy = false;
      ctx.toast(err.message || "Daha geniş pay getirilemedi.", true);
      updateExpandButtonVisibility();
    }
  }

  function updatePrepareNoteUI() {
    if (!refs.prepareNote) return;
    if (!prepareState || prepareState.state === "ready") {
      refs.prepareNote.hidden = true;
      refs.prepareNote.replaceChildren();
      return;
    }

    refs.prepareNote.hidden = false;
    refs.prepareNote.replaceChildren();
    refs.prepareNote.classList.toggle(
      "is-error",
      prepareState.state === "failed"
    );

    if (prepareState.state === "preparing") {
      const pct = Math.round(prepareState.percent || 0);
      refs.prepareNote.appendChild(
        el(
          "span",
          null,
          prepareState.message || "30 saniyelik paylar getiriliyor"
        )
      );
      const barWrap = el("div", "prepare-strip-bar");
      const track = el("div", "progress-track");
      const fill = el("div", "progress-fill");
      fill.style.width = `${Math.max(4, Math.min(100, pct))}%`;
      track.appendChild(fill);
      barWrap.appendChild(track);
      refs.prepareNote.appendChild(barWrap);
      refs.prepareNote.appendChild(el("span", "tabular", `%${pct}`));
    } else if (prepareState.state === "failed") {
      refs.prepareNote.appendChild(createIcon("alert", "icon icon-sm"));
      refs.prepareNote.appendChild(
        el(
          "span",
          "banner-text",
          prepareState.message ||
            "Kayıt Kick'te bulunamadığı için 30 saniyelik pay getirilemedi; mevcut klip kullanılabilir."
        )
      );
    }
  }

  function updateUnsavedAndActionsUI() {
    if (!refs.unsavedBar || !refs.dlClipLink) return;
    const dirty = isDirty();
    const isRunning = recutState && recutState.status === "running";
    const isFailed = recutState && recutState.status === "failed";

    // Strictly ONE primary button per view:
    // Save is primary when dirty; otherwise "Klibi indir" is primary!
    if (dirty || isRunning) {
      // The file on disk is still the previous cut, so it must not be offered as the new one.
      refs.dlClipLink.className = "btn btn-secondary is-disabled";
      refs.dlClipLink.removeAttribute("href");
      refs.dlClipLink.setAttribute("aria-disabled", "true");
      refs.dlClipLink.title = isRunning
        ? "Klip kesiliyor, bitince indirebilirsin"
        : "Önce değişikliği kaydet";
    } else {
      refs.dlClipLink.className = "btn btn-primary";
      refs.dlClipLink.href = clipDownloadUrl(clip);
      refs.dlClipLink.removeAttribute("aria-disabled");
      refs.dlClipLink.title = "";
    }

    if (!dirty && !isRunning && !isFailed) {
      refs.unsavedBar.hidden = true;
      refs.unsavedBar.replaceChildren();
      return;
    }

    refs.unsavedBar.hidden = false;
    refs.unsavedBar.replaceChildren();

    if (isRunning) {
      const pct = Math.round(recutState.percent || 0);
      const progWrap = el("div", "recut-progress-wrap");
      const labelRow = el("div", "recut-progress-label");
      labelRow.append(
        el("span", null, "Klip kesiliyor"),
        el("span", "tabular", `%${pct}`)
      );
      const track = el("div", "progress-track");
      const fill = el("div", "progress-fill");
      fill.style.width = `${Math.max(3, Math.min(100, pct))}%`;
      track.appendChild(fill);
      progWrap.append(labelRow, track);
      refs.unsavedBar.appendChild(progWrap);
      return;
    }

    if (dirty) {
      const head = el("div", "unsaved-head");
      head.appendChild(el("span", null, "Kaydedilmemiş değişiklik"));
      refs.unsavedBar.appendChild(head);
    }

    if (isFailed && recutState.error) {
      refs.unsavedBar.appendChild(el("p", "rec-note is-danger", recutState.error));
    }

    if (dirty) {
      const row = el("div", "unsaved-actions");
      const saveBtn = makeButton({
        variant: "primary",
        label: "Değişikliği kaydet",
        icon: "check",
        onClick: () => handleSave(saveBtn),
      });
      const revertBtn = makeButton({
        variant: "quiet",
        label: "Geri al",
        onClick: () => handleRevert(),
      });
      row.append(saveBtn, revertBtn);
      refs.unsavedBar.appendChild(row);
    }
  }

  async function handleSave(btn) {
    if (!clip) return;
    const trimmedTitle = draftTitle.trim();
    if (!trimmedTitle) {
      ctx.toast("Klip başlığı boş olamaz.", true);
      if (refs.titleInput) refs.titleInput.focus();
      return;
    }
    setButtonBusy(btn, true, "Kaydediliyor…");
    try {
      const res = await recutClip(clip.id, {
        start_sec: Number(draftStart.toFixed(3)),
        end_sec: Number(draftEnd.toFixed(3)),
        layout: draftLayout,
        focus_x: draftFocusX,
        title: trimmedTitle,
      });
      if (destroyed) return;
      recutState = res.recut || {
        clip_id: clip.id,
        status: "running",
        percent: 0,
        message: "Değişiklik kaydediliyor",
      };
      updateUnsavedAndActionsUI();
    } catch (err) {
      if (destroyed) return;
      setButtonBusy(btn, false);
      ctx.toast(err.message || "Değişiklik kaydedilemedi.", true);
    }
  }

  function handleRevert() {
    if (!clip) return;
    resetDraftFromClip(clip);
    recutState = null;
    if (refs.titleInput) refs.titleInput.value = draftTitle;
    if (refs.layoutSelect) refs.layoutSelect.value = draftLayout;
    if (refs.focusField) refs.focusField.hidden = draftLayout !== "larkcia";
    if (refs.focusSlider) refs.focusSlider.value = String(draftFocusX);
    if (refs.focusValSpan) {
      refs.focusValSpan.textContent = `${Math.round(draftFocusX * 100)}%`;
    }
    seekToStreamTime(draftStart);
    updateTimelineUI();
    updateUnsavedAndActionsUI();
    updateExpandButtonVisibility();
  }

  function renderDeleteSlot() {
    if (!refs.deleteSlot) return;
    refs.deleteSlot.replaceChildren();
    if (!confirmDelete) {
      const delBtn = makeButton({
        variant: "danger",
        label: "Sil",
        icon: "trash",
        onClick: () => {
          confirmDelete = true;
          renderDeleteSlot();
        },
      });
      refs.deleteSlot.appendChild(delBtn);
    } else {
      const box = el("div", "delete-confirm");
      box.appendChild(el("span", null, "Klip silinsin mi?"));
      const btns = el("div", "delete-confirm-actions");
      const yesBtn = makeButton({
        variant: "danger",
        label: "Evet, sil",
        compact: true,
        onClick: async () => {
          if (deleteBusy) return;
          deleteBusy = true;
          setButtonBusy(yesBtn, true, "Siliniyor…");
          try {
            await deleteClip(clip.id);
            if (destroyed) return;
            ctx.state.clips = ctx.state.clips.filter((c) => c.id !== clip.id);
            ctx.toast("Klip silindi.");
            // Clear dirty state so navigating away doesn't prompt
            clip = null;
            ctx.navigate("#/klipler", true);
          } catch (err) {
            if (destroyed) return;
            deleteBusy = false;
            setButtonBusy(yesBtn, false);
            ctx.toast(err.message || "Klip silinemedi.", true);
          }
        },
      });
      const noBtn = makeButton({
        variant: "quiet",
        label: "Vazgeç",
        compact: true,
        onClick: () => {
          confirmDelete = false;
          renderDeleteSlot();
        },
      });
      btns.append(noBtn, yesBtn);
      box.appendChild(btns);
      refs.deleteSlot.appendChild(box);
    }
  }

  function onKeyDown(e) {
    if (destroyed || !clip) return;
    const tag = (e.target && e.target.tagName) || "";
    if (
      tag === "INPUT" ||
      tag === "TEXTAREA" ||
      tag === "SELECT" ||
      (e.target && e.target.isContentEditable)
    ) {
      if (e.key === "Escape") {
        e.target.blur();
      }
      return;
    }

    if (e.metaKey || e.ctrlKey || e.altKey) return;

    if (e.code === "Space") {
      e.preventDefault();
      togglePlay();
    } else if (e.key === "ArrowLeft") {
      e.preventDefault();
      const step = e.shiftKey ? FRAME_STEP_SEC : 1.0;
      seekToStreamTime(currentStreamTime() - step);
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      const step = e.shiftKey ? FRAME_STEP_SEC : 1.0;
      seekToStreamTime(currentStreamTime() + step);
    } else if (e.code === "KeyI") {
      e.preventDefault();
      setStartToPlayhead();
    } else if (e.code === "KeyO") {
      e.preventDefault();
      setEndToPlayhead();
    } else if (e.code === "KeyN") {
      const { nextId } = getNeighbors();
      if (nextId) {
        e.preventDefault();
        ctx.navigate(`#/klip/${nextId}`);
      }
    } else if (e.code === "KeyP") {
      const { prevId } = getNeighbors();
      if (prevId) {
        e.preventDefault();
        ctx.navigate(`#/klip/${prevId}`);
      }
    } else if (e.key === "Escape") {
      e.preventDefault();
      ctx.navigate("#/klipler");
    }
  }

  window.addEventListener("keydown", onKeyDown);

  function buildLoadingSkeleton() {
    const wrap = el("div", "editor-grid");
    const stage = el("div", "skeleton skeleton-thumb");
    const side = el("div", "editor-side");
    side.append(
      el("div", "skeleton skeleton-line"),
      el("div", "skeleton skeleton-line-short"),
      el("div", "skeleton skeleton-row")
    );
    const tl = el("div", "timeline-section");
    const strip = el("div", "skeleton");
    strip.style.height = "72px";
    tl.appendChild(strip);
    wrap.append(stage, side, tl);
    return wrap;
  }

  initLoad();

  return {
    el: container,
    update: updateNeighborsUI,
    hasUnsavedChanges() {
      return isDirty();
    },
    onRecutEvent(state) {
      if (!clip || state.clip_id !== clip.id) return;
      recutState = state;
      updateUnsavedAndActionsUI();
    },
    onRecutDone(updatedClip) {
      if (!clip || updatedClip.id !== clip.id) return;
      const sectionChanged =
        updatedClip.section_start_sec !== clip.section_start_sec ||
        updatedClip.section_end_sec !== clip.section_end_sec;
      clip = {
        ...clip,
        ...updatedClip,
        file_exists: true,
      };
      recutState = null;
      resetDraftFromClip(clip);
      syncSourceBoundsFromClip(clip);

      if (refs.titleInput) refs.titleInput.value = draftTitle;
      if (refs.layoutSelect) refs.layoutSelect.value = draftLayout;
      if (refs.focusField) refs.focusField.hidden = draftLayout !== "larkcia";
      if (refs.focusSlider) refs.focusSlider.value = String(draftFocusX);
      if (refs.focusValSpan) {
        refs.focusValSpan.textContent = `${Math.round(draftFocusX * 100)}%`;
      }
      if (sectionChanged) {
        const pos = currentStreamTime();
        if (videoEl) {
          videoEl.src = clipSourceUrl(clip);
          videoEl.load();
          videoEl.addEventListener(
            "loadedmetadata",
            () => seekToStreamTime(pos),
            { once: true }
          );
        }
        if (refs.stripImg) refs.stripImg.src = clipStripUrl(clip);
        rebuildRuler();
      }
      updateTimelineUI();
      updateUnsavedAndActionsUI();
      updateExpandButtonVisibility();
      ctx.toast("Değişiklik kaydedildi.");
    },
    onSourcePrepareEvent(evt) {
      if (!clip || evt.clip_id !== clip.id) return;
      if (evt.state === "ready" && evt.clip) {
        applyPreparedClip(evt.clip);
        ctx.toast("30 saniyelik paylar hazır.");
      } else {
        prepareState = evt;
        if (evt.state === "failed") {
          expandBusy = false;
        }
        updatePrepareNoteUI();
        updateExpandButtonVisibility();
      }
    },
    destroy() {
      destroyed = true;
      stopRaf();
      window.removeEventListener("keydown", onKeyDown);
      if (videoEl) {
        try {
          videoEl.pause();
          videoEl.removeAttribute("src");
          videoEl.load();
        } catch {
          // ignore
        }
      }
    },
  };
}
