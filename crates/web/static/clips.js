import { clipDownloadUrl, clipThumbUrl, clipVideoUrl } from "./api.js";
import {
  el,
  formatClipTime,
  formatHMS,
  formatShortDuration,
  formatStreamDate,
  isTouchPrimary,
  makeButton,
} from "./format.js";
import { createIcon } from "./icons.js";

const PREVIEW_DELAY_MS = 250;

export function createClipsView(ctx) {
  const container = el("div", "clips-view");
  let activePreviewStop = null;
  let destroyed = false;

  function render() {
    if (destroyed) return;
    stopActivePreview();
    container.replaceChildren();

    const allClips = ctx.state.clips;
    const recordings = ctx.state.recordings;
    const recMap = new Map(recordings.map((r) => [r.id, r]));

    if (ctx.state.loadingClips && allClips.length === 0) {
      container.appendChild(buildSkeleton());
      return;
    }

    if (ctx.state.clipsError && allClips.length === 0) {
      container.appendChild(
        buildErrorState(ctx.state.clipsError, () => ctx.refreshAll())
      );
      return;
    }

    const filterRecId = ctx.state.clipFilterRecordingId;
    const sortMode = ctx.state.clipSortMode;

    const filtered = filterRecId
      ? allClips.filter((c) => String(c.recording_id) === String(filterRecId))
      : allClips.slice();

    // Header
    const head = el("div", "page-head");
    const titleWrap = el("div", "page-title-wrap");
    titleWrap.appendChild(el("h1", "page-title", "Klipler"));
    titleWrap.appendChild(el("span", "page-count", String(filtered.length)));
    head.appendChild(titleWrap);

    const controls = el("div", "page-controls");

    // Stream filter select
    const filterLabel = el("label", "sr-only", "Yayın filtresi");
    filterLabel.htmlFor = "clip-stream-filter";
    const filterSelect = el("select", "select control-select");
    filterSelect.id = "clip-stream-filter";
    filterSelect.setAttribute("aria-label", "Yayın filtresi");

    const allOpt = el("option", null, "Tüm yayınlar");
    allOpt.value = "";
    filterSelect.appendChild(allOpt);

    const recIdsWithClips = new Set(allClips.map((c) => c.recording_id));
    const filterRecordings = recordings.filter((r) => recIdsWithClips.has(r.id));
    for (const rec of filterRecordings) {
      const opt = document.createElement("option");
      opt.value = String(rec.id);
      const dateStr = formatStreamDate(rec.published_at || rec.created_at);
      opt.textContent = `${dateStr} — ${rec.title}`;
      filterSelect.appendChild(opt);
    }
    filterSelect.value = filterRecId ? String(filterRecId) : "";
    filterSelect.addEventListener("change", () => {
      ctx.state.clipFilterRecordingId = filterSelect.value || null;
      render();
    });

    // Sort select
    const sortLabel = el("label", "sr-only", "Sıralama");
    sortLabel.htmlFor = "clip-sort-select";
    const sortSelect = el("select", "select control-select");
    sortSelect.id = "clip-sort-select";
    sortSelect.setAttribute("aria-label", "Sıralama");

    const optScore = el("option", null, "Sırala: Puan");
    optScore.value = "score";
    const optOrder = el("option", null, "Sırala: Yayın sırası");
    optOrder.value = "order";
    sortSelect.append(optScore, optOrder);
    sortSelect.value = sortMode;
    sortSelect.addEventListener("change", () => {
      ctx.state.clipSortMode = sortSelect.value;
      render();
    });

    controls.append(filterLabel, filterSelect, sortLabel, sortSelect);
    head.appendChild(controls);
    container.appendChild(head);

    if (allClips.length === 0) {
      const empty = el("div", "state-box");
      empty.appendChild(el("h2", "state-title", "Henüz klip yok"));
      empty.appendChild(
        el(
          "p",
          "state-desc",
          "Bir yayından klip çıkarmak için Yayınlar sekmesine geçip bir kayıt seçebilirsiniz."
        )
      );
      const goBtn = makeButton({
        variant: "primary",
        label: "Yayınlara git",
        icon: "play",
        onClick: () => ctx.navigate("#/yayinlar"),
      });
      empty.appendChild(goBtn);
      container.appendChild(empty);
      return;
    }

    if (filtered.length === 0) {
      const empty = el("div", "state-box");
      empty.appendChild(
        el("h2", "state-title", "Bu yayında henüz klip yok")
      );
      empty.appendChild(
        el(
          "p",
          "state-desc",
          "Filtreyi temizleyerek tüm yayınların kliplerini görebilirsiniz."
        )
      );
      empty.appendChild(
        makeButton({
          variant: "secondary",
          label: "Tüm yayınları göster",
          onClick: () => {
            ctx.state.clipFilterRecordingId = null;
            render();
          },
        })
      );
      container.appendChild(empty);
      return;
    }

    // Group clips per stream, newest stream first
    const groupsMap = new Map();
    for (const clip of filtered) {
      if (!groupsMap.has(clip.recording_id)) {
        const rec = recMap.get(clip.recording_id);
        const ts =
          (rec && (rec.published_at || rec.created_at)) ||
          clip.recording_published_at ||
          clip.created_at ||
          0;
        groupsMap.set(clip.recording_id, {
          recordingId: clip.recording_id,
          timestamp: ts,
          duration: (rec && rec.duration_sec) || clip.video_duration_sec || null,
          title: (rec && rec.title) || clip.recording_title || "",
          clips: [],
        });
      }
      groupsMap.get(clip.recording_id).clips.push(clip);
    }

    const groups = Array.from(groupsMap.values()).sort(
      (a, b) => b.timestamp - a.timestamp || b.recordingId - a.recordingId
    );

    const flatOrder = [];
    for (const group of groups) {
      if (sortMode === "order") {
        group.clips.sort((a, b) => a.start_sec - b.start_sec || a.id - b.id);
      } else {
        group.clips.sort(
          (a, b) => b.score - a.score || a.start_sec - b.start_sec || a.id - b.id
        );
      }

      const section = el("section", "stream-group");
      const groupHead = el("div", "stream-group-head");
      groupHead.appendChild(
        el("h2", "stream-group-date", formatStreamDate(group.timestamp))
      );
      const metaParts = [];
      if (group.duration) {
        metaParts.push(formatShortDuration(group.duration));
      }
      metaParts.push(`${group.clips.length} klip`);
      groupHead.appendChild(
        el("span", "stream-group-meta", metaParts.join(" · "))
      );
      section.appendChild(groupHead);

      const grid = el("div", "clips-grid");
      for (const clip of group.clips) {
        flatOrder.push(clip.id);
        grid.appendChild(buildClipItem(clip));
      }
      section.appendChild(grid);
      container.appendChild(section);
    }

    ctx.state.clipOrder = flatOrder;
  }

  function stopActivePreview() {
    if (activePreviewStop) {
      const fn = activePreviewStop;
      activePreviewStop = null;
      fn();
    }
  }

  function buildClipItem(clip) {
    const article = el("article", "clip-item");
    const link = el("a", "clip-link");
    link.href = `#/klip/${clip.id}`;

    const thumbWrap = el("div", "clip-thumb-wrap");
    const img = el("img", "clip-thumb");
    img.src = clipThumbUrl(clip);
    img.alt = clip.title || "Klip küçük resmi";
    img.loading = "lazy";
    img.decoding = "async";
    thumbWrap.appendChild(img);

    const scoreTag = el("span", "clip-tag clip-tag-score", String(clip.score));
    scoreTag.title = "Puan";
    const durTag = el(
      "span",
      "clip-tag clip-tag-duration",
      formatClipTime(Math.max(0, clip.end_sec - clip.start_sec))
    );
    thumbWrap.append(scoreTag, durTag);

    const progBar = el("div", "clip-preview-bar");
    const progFill = el("div", "clip-preview-fill");
    progBar.appendChild(progFill);
    thumbWrap.appendChild(progBar);

    link.appendChild(thumbWrap);
    article.appendChild(link);

    // Body below thumbnail (no box, no border)
    const body = el("div", "clip-body");
    const metaCol = el("div", "clip-meta-col");

    const titleLink = el("a", "clip-title-link");
    titleLink.href = `#/klip/${clip.id}`;
    const titleEl = el("h3", "clip-title", clip.title || "İsimsiz klip");
    titleLink.appendChild(titleEl);
    metaCol.appendChild(titleLink);

    const rangeText = `${formatHMS(clip.start_sec)} – ${formatHMS(clip.end_sec)}`;
    metaCol.appendChild(el("p", "clip-range", rangeText));
    body.appendChild(metaCol);

    // Quiet download icon button (hover/focus on desktop, always visible on touch)
    const dlLink = el("a", "btn btn-quiet btn-icon clip-dl-btn");
    dlLink.href = clipDownloadUrl(clip);
    dlLink.setAttribute("download", "");
    dlLink.setAttribute("aria-label", "Klibi indir");
    dlLink.title = "Klibi indir";
    dlLink.addEventListener("click", (e) => ctx.downloadClip(e, clip));
    dlLink.appendChild(createIcon("download"));
    body.appendChild(dlLink);

    article.appendChild(body);

    // Hover / keyboard focus preview after 250ms (disabled on touch devices)
    if (!isTouchPrimary() && clip.file_exists) {
      let timer = null;
      let video = null;
      let rafId = null;

      const stopPreview = () => {
        if (timer !== null) {
          clearTimeout(timer);
          timer = null;
        }
        if (rafId !== null) {
          cancelAnimationFrame(rafId);
          rafId = null;
        }
        progBar.classList.remove("is-active");
        progFill.style.width = "0%";
        if (video) {
          try {
            video.pause();
            video.removeAttribute("src");
            video.load();
          } catch {
            // ignore
          }
          video.remove();
          video = null;
        }
      };

      const startPreview = () => {
        if (destroyed || video || timer !== null) return;
        timer = setTimeout(() => {
          timer = null;
          if (destroyed) return;
          stopActivePreview();
          activePreviewStop = stopPreview;

          video = document.createElement("video");
          video.className = "clip-preview-video";
          video.muted = true;
          video.playsInline = true;
          video.loop = true;
          video.preload = "auto";
          video.src = clipVideoUrl(clip);

          const tick = () => {
            if (!video) return;
            if (video.duration > 0) {
              const pct = Math.min(100, (video.currentTime / video.duration) * 100);
              progFill.style.width = `${pct.toFixed(1)}%`;
            }
            rafId = requestAnimationFrame(tick);
          };

          video.addEventListener("playing", () => {
            if (!video) return;
            video.classList.add("is-ready");
            progBar.classList.add("is-active");
            if (rafId === null) rafId = requestAnimationFrame(tick);
          });

          thumbWrap.insertBefore(video, scoreTag);
          video.play().catch(() => {
            stopPreview();
          });
        }, PREVIEW_DELAY_MS);
      };

      link.addEventListener("pointerenter", (e) => {
        if (e.pointerType === "touch") return;
        startPreview();
      });
      link.addEventListener("pointerleave", () => {
        if (activePreviewStop === stopPreview) activePreviewStop = null;
        stopPreview();
      });
      link.addEventListener("focus", startPreview);
      link.addEventListener("blur", () => {
        if (activePreviewStop === stopPreview) activePreviewStop = null;
        stopPreview();
      });
    }

    return article;
  }

  function buildSkeleton() {
    const wrap = el("div", "clips-skeleton");
    const head = el("div", "page-head");
    const t = el("div", "skeleton");
    t.style.width = "160px";
    t.style.height = "30px";
    head.appendChild(t);
    wrap.appendChild(head);

    const grid = el("div", "clips-grid");
    for (let i = 0; i < 6; i++) {
      const card = el("div", "clip-item");
      card.appendChild(el("div", "skeleton skeleton-thumb"));
      card.appendChild(el("div", "skeleton skeleton-line"));
      card.appendChild(el("div", "skeleton skeleton-line-short"));
      grid.appendChild(card);
    }
    wrap.appendChild(grid);
    return wrap;
  }

  function buildErrorState(message, onRetry) {
    const box = el("div", "state-box");
    box.appendChild(createIcon("alert", "icon icon-lg"));
    box.appendChild(el("h2", "state-title", "Klipler yüklenemedi"));
    box.appendChild(el("p", "state-desc", message));
    box.appendChild(
      makeButton({
        variant: "secondary",
        label: "Tekrar dene",
        icon: "refresh",
        onClick: onRetry,
      })
    );
    return box;
  }

  render();

  return {
    el: container,
    update: render,
    destroy() {
      destroyed = true;
      stopActivePreview();
    },
  };
}
