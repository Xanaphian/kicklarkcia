import { enqueueRecording, retryRecording, scanRecordings } from "./api.js";
import {
  el,
  formatDayAndTime,
  formatShortDuration,
  formatStepName,
  formatStreamDateTime,
  makeButton,
  setButtonBusy,
} from "./format.js";
import { createIcon } from "./icons.js";

const STEPS = [
  { key: "downloading", label: "İndiriliyor" },
  { key: "analyzing", label: "İzleniyor" },
  { key: "cutting", label: "Kesiliyor" },
];

export function createRecordingsView(ctx) {
  const container = el("div", "recordings-view");
  let scanning = false;
  const busyIds = new Set();

  function render() {
    container.replaceChildren();

    const recordings = ctx.state.recordings;

    const head = el("div", "page-head");
    const titleWrap = el("div", "page-title-wrap");
    titleWrap.appendChild(el("h1", "page-title", "Yayınlar"));
    titleWrap.appendChild(el("span", "page-count", String(recordings.length)));
    head.appendChild(titleWrap);

    const scanBtn = makeButton({
      variant: "secondary",
      label: "Şimdi kontrol et",
      icon: "refresh",
      onClick: () => handleScan(scanBtn),
    });
    if (scanning) setButtonBusy(scanBtn, true, "Kontrol ediliyor…");
    head.appendChild(scanBtn);
    container.appendChild(head);

    if (ctx.state.loadingRecordings && recordings.length === 0) {
      for (let i = 0; i < 5; i++) {
        container.appendChild(el("div", "skeleton skeleton-row"));
      }
      return;
    }

    if (ctx.state.recordingsError && recordings.length === 0) {
      const box = el("div", "state-box");
      box.appendChild(createIcon("alert", "icon icon-lg"));
      box.appendChild(el("h2", "state-title", "Yayınlar yüklenemedi"));
      box.appendChild(el("p", "state-desc", ctx.state.recordingsError));
      box.appendChild(
        makeButton({
          variant: "secondary",
          label: "Tekrar dene",
          icon: "refresh",
          onClick: () => ctx.refreshAll(),
        })
      );
      container.appendChild(box);
      return;
    }

    if (recordings.length === 0) {
      const empty = el("div", "state-box");
      empty.appendChild(el("h2", "state-title", "Henüz yayın bulunamadı"));
      empty.appendChild(
        el(
          "p",
          "state-desc",
          "Kanaldaki geçmiş yayınları listelemek için kontrol başlatabilirsiniz."
        )
      );
      const firstScanBtn = makeButton({
        variant: "primary",
        label: "Şimdi kontrol et",
        icon: "refresh",
        onClick: () => handleScan(firstScanBtn),
      });
      empty.appendChild(firstScanBtn);
      container.appendChild(empty);
      return;
    }

    const list = el("div", "rec-list");
    for (const rec of recordings) {
      list.appendChild(buildRow(rec));
    }
    container.appendChild(list);
  }

  function buildRow(rec) {
    const row = el("div", "rec-row");
    const main = el("div", "rec-row-main");

    const ts = rec.published_at || rec.created_at;
    main.appendChild(el("div", "rec-date", formatStreamDateTime(ts)));
    main.appendChild(el("div", "rec-title", rec.title || "İsimsiz yayın"));
    main.appendChild(
      el("div", "rec-length", rec.is_live ? "Canlı" : formatShortDuration(rec.duration_sec))
    );

    // State label
    const stateEl = el("div", "rec-state");
    const isRunning =
      rec.status === "downloading" ||
      rec.status === "analyzing" ||
      rec.status === "cutting";
    const isQuotaPaused = isRunning && rec.quota_resume_at !== null && rec.quota_resume_at !== undefined;

    if (rec.is_live) {
      stateEl.textContent = "Canlı yayın sürüyor";
    } else if (isQuotaPaused) {
      stateEl.textContent = "Kota bekleniyor";
      stateEl.classList.add("is-quota");
    } else if (isRunning) {
      stateEl.textContent = formatStepName(rec.status);
      stateEl.classList.add("is-running");
    } else if (rec.status === "failed") {
      stateEl.textContent = "Hata oluştu";
      stateEl.classList.add("is-failed");
    } else if (rec.status === "done") {
      stateEl.textContent =
        rec.clip_count > 0 ? "Tamamlandı" : "Tamamlandı (klip yok)";
    } else if (rec.queued) {
      stateEl.textContent = "Sırada bekliyor";
    } else if (rec.availability === "subscriber_only") {
      stateEl.textContent = "Abonelere özel";
    } else if (rec.availability === "private") {
      stateEl.textContent = "Gizli kayıt";
    } else {
      stateEl.textContent = "İşlenmedi";
    }
    main.appendChild(stateEl);

    // Single fitting action
    const actionWrap = el("div", "rec-action");
    if (rec.status === "done" && rec.clip_count > 0) {
      actionWrap.appendChild(
        makeButton({
          variant: "secondary",
          label: `Klipleri aç (${rec.clip_count})`,
          icon: "scissors",
          onClick: () => {
            ctx.state.clipFilterRecordingId = String(rec.id);
            ctx.navigate("#/klipler");
          },
        })
      );
    } else if (rec.status === "failed") {
      const retryBtn = makeButton({
        variant: "secondary",
        label: "Tekrar dene",
        icon: "refresh",
        onClick: () => handleRetry(rec.id, retryBtn),
      });
      if (busyIds.has(rec.id)) setButtonBusy(retryBtn, true, "Başlatılıyor…");
      actionWrap.appendChild(retryBtn);
    } else if (rec.status === "found" && !rec.queued && !rec.is_live) {
      const enqBtn = makeButton({
        variant: "secondary",
        label: "Klip çıkar",
        icon: "scissors",
        onClick: () => handleEnqueue(rec.id, enqBtn),
      });
      if (busyIds.has(rec.id)) setButtonBusy(enqBtn, true, "Sıraya alınıyor…");
      actionWrap.appendChild(enqBtn);
    }
    main.appendChild(actionWrap);
    row.appendChild(main);

    // Expanded details for running, quota-paused, or failed rows
    if (isRunning) {
      const detail = el("div", "rec-detail");
      const stepsBar = el("div", "rec-steps");
      const activeIdx = STEPS.findIndex((s) => s.key === rec.status);
      STEPS.forEach((step, idx) => {
        const sEl = el("div", "rec-step");
        if (idx < activeIdx) sEl.classList.add("is-done");
        else if (idx === activeIdx) sEl.classList.add("is-current");
        sEl.append(el("span", "rec-step-dot"), el("span", null, step.label));
        stepsBar.appendChild(sEl);
      });
      detail.appendChild(stepsBar);

      const pct = Math.max(0, Math.min(100, Math.round(rec.progress_percent || 0)));
      const progRow = el("div", "rec-progress-row");
      const track = el("div", "progress-track");
      const fill = el("div", "progress-fill");
      fill.style.width = `${pct}%`;
      track.appendChild(fill);
      progRow.append(track, el("span", "rec-progress-pct", `%${pct}`));
      detail.appendChild(progRow);

      const noteText = isQuotaPaused
        ? `Antigravity kotası doldu. Devam edeceği zaman: ${formatDayAndTime(rec.quota_resume_at)}`
        : rec.progress_message;
      if (noteText) {
        const note = el("p", "rec-note", noteText);
        if (isQuotaPaused) note.classList.add("is-warning");
        detail.appendChild(note);
      }
      row.appendChild(detail);
    } else if (rec.status === "failed" && rec.error_message) {
      const detail = el("div", "rec-detail");
      detail.appendChild(el("p", "rec-note is-danger", rec.error_message));
      row.appendChild(detail);
    }

    return row;
  }

  async function handleScan(btn) {
    if (scanning) return;
    scanning = true;
    setButtonBusy(btn, true, "Kontrol ediliyor…");
    try {
      const res = await scanRecordings();
      await ctx.refreshRecordings();
      if (res.discovered > 0) {
        ctx.toast(`${res.discovered} yeni yayın bulundu.`);
      } else {
        ctx.toast("Yeni yayın yok.");
      }
    } catch (err) {
      ctx.toast(err.message || "Kanal kontrol edilemedi.", true);
    } finally {
      scanning = false;
      render();
    }
  }

  async function handleEnqueue(id, btn) {
    if (busyIds.has(id)) return;
    busyIds.add(id);
    setButtonBusy(btn, true, "Sıraya alınıyor…");
    try {
      await enqueueRecording(id);
      await ctx.refreshRecordings();
      ctx.toast("Yayın sıraya alındı.");
    } catch (err) {
      ctx.toast(err.message || "Sıraya alınamadı.", true);
    } finally {
      busyIds.delete(id);
      render();
    }
  }

  async function handleRetry(id, btn) {
    if (busyIds.has(id)) return;
    busyIds.add(id);
    setButtonBusy(btn, true, "Başlatılıyor…");
    try {
      await retryRecording(id);
      await ctx.refreshRecordings();
      ctx.toast("Tekrar denemek için sıraya alındı.");
    } catch (err) {
      ctx.toast(err.message || "Tekrar denenemedi.", true);
    } finally {
      busyIds.delete(id);
      render();
    }
  }

  render();

  return {
    el: container,
    update: render,
    destroy() {},
  };
}
