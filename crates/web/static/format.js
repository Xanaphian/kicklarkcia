import { createIcon } from "./icons.js";

const MONTHS_TR = [
  "Oca",
  "Şub",
  "Mar",
  "Nis",
  "May",
  "Haz",
  "Tem",
  "Ağu",
  "Eyl",
  "Eki",
  "Kas",
  "Ara",
];

function pad2(n) {
  return String(Math.floor(Math.max(0, n))).padStart(2, "0");
}

export function formatHMS(totalSec) {
  if (!Number.isFinite(totalSec) || totalSec < 0) return "00:00:00";
  const rounded = Math.floor(totalSec);
  const h = Math.floor(rounded / 3600);
  const m = Math.floor((rounded % 3600) / 60);
  const s = rounded % 60;
  return `${pad2(h)}:${pad2(m)}:${pad2(s)}`;
}

export function formatHMSTenths(totalSec) {
  if (!Number.isFinite(totalSec) || totalSec < 0) return "00:00:00.0";
  const tenths = Math.round(totalSec * 10);
  const whole = Math.floor(tenths / 10);
  const frac = tenths % 10;
  const h = Math.floor(whole / 3600);
  const m = Math.floor((whole % 3600) / 60);
  const s = whole % 60;
  return `${pad2(h)}:${pad2(m)}:${pad2(s)}.${frac}`;
}

export function formatClipTime(totalSec) {
  if (!Number.isFinite(totalSec) || totalSec < 0) return "00:00";
  const rounded = Math.floor(totalSec);
  const h = Math.floor(rounded / 3600);
  const m = Math.floor((rounded % 3600) / 60);
  const s = rounded % 60;
  if (h > 0) return `${pad2(h)}:${pad2(m)}:${pad2(s)}`;
  return `${pad2(m)}:${pad2(s)}`;
}

export function formatShortDuration(totalSec) {
  if (!Number.isFinite(totalSec) || totalSec <= 0) return "—";
  const rounded = Math.round(totalSec);
  const h = Math.floor(rounded / 3600);
  const m = Math.floor((rounded % 3600) / 60);
  const s = rounded % 60;
  if (h > 0) {
    return m > 0 ? `${h} sa ${m} dk` : `${h} sa`;
  }
  if (m > 0) {
    return s > 0 ? `${m} dk ${s} sn` : `${m} dk`;
  }
  return `${s} sn`;
}

export function formatStreamDate(unixSec) {
  if (!Number.isFinite(unixSec) || unixSec <= 0) return "Tarih bilinmiyor";
  const d = new Date(unixSec * 1000);
  const day = d.getDate();
  const month = MONTHS_TR[d.getMonth()];
  const year = d.getFullYear();
  return `${day} ${month} ${year}`;
}

export function formatStreamDateTime(unixSec) {
  if (!Number.isFinite(unixSec) || unixSec <= 0) return "—";
  const d = new Date(unixSec * 1000);
  const day = d.getDate();
  const month = MONTHS_TR[d.getMonth()];
  const year = d.getFullYear();
  return `${day} ${month} ${year}, ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

/** "26 Aralık Cumartesi, saat 04:39", in the viewer's own time zone. */
export function formatDayAndTime(unixSec) {
  const d = new Date(unixSec * 1000);
  const day = d.toLocaleDateString("tr-TR", { day: "numeric", month: "long" });
  const weekday = d.toLocaleDateString("tr-TR", { weekday: "long" });
  return `${day} ${weekday}, saat ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

export function formatStepName(status) {
  switch (status) {
    case "downloading":
      return "İndiriliyor";
    case "analyzing":
      return "İzleniyor";
    case "cutting":
      return "Kesiliyor";
    case "done":
      return "Tamamlandı";
    case "failed":
      return "Hata";
    case "found":
    default:
      return "Hazır";
  }
}

export function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
}

export function makeButton({
  variant = "secondary",
  label = "",
  icon = null,
  iconOnly = false,
  compact = false,
  type = "button",
  ariaLabel = null,
  onClick = null,
}) {
  const btn = document.createElement("button");
  btn.type = type;
  const classes = ["btn", `btn-${variant}`];
  if (iconOnly) classes.push("btn-icon");
  if (compact) classes.push("btn-compact");
  btn.className = classes.join(" ");
  if (ariaLabel) btn.setAttribute("aria-label", ariaLabel);

  if (icon) {
    btn.appendChild(createIcon(icon, compact ? "icon icon-sm" : "icon"));
  }
  if (label && !iconOnly) {
    const span = document.createElement("span");
    span.className = "btn-label";
    span.textContent = label;
    btn.appendChild(span);
  }
  if (onClick) btn.addEventListener("click", onClick);
  return btn;
}

export function setButtonBusy(btn, busy, busyLabel) {
  if (!btn) return;
  if (busy) {
    if (!btn.dataset.origWidth) {
      const rect = btn.getBoundingClientRect();
      if (rect.width > 0) {
        btn.style.minWidth = `${Math.ceil(rect.width)}px`;
        btn.dataset.origWidth = "1";
      }
    }
    btn.disabled = true;
    btn.classList.add("is-busy");
    const labelEl = btn.querySelector(".btn-label");
    if (labelEl && busyLabel) {
      if (!btn.dataset.origLabel) {
        btn.dataset.origLabel = labelEl.textContent;
      }
      labelEl.textContent = busyLabel;
    }
    const existingIcon = btn.querySelector(".icon");
    if (existingIcon) existingIcon.style.display = "none";
    if (!btn.querySelector(".btn-spinner")) {
      const spinner = document.createElement("span");
      spinner.className = "btn-spinner";
      spinner.setAttribute("aria-hidden", "true");
      btn.insertBefore(spinner, btn.firstChild);
    }
  } else {
    btn.disabled = false;
    btn.classList.remove("is-busy");
    const spinner = btn.querySelector(".btn-spinner");
    if (spinner) spinner.remove();
    const existingIcon = btn.querySelector(".icon");
    if (existingIcon) existingIcon.style.display = "";
    const labelEl = btn.querySelector(".btn-label");
    if (labelEl && btn.dataset.origLabel) {
      labelEl.textContent = btn.dataset.origLabel;
      delete btn.dataset.origLabel;
    }
    if (btn.dataset.origWidth) {
      btn.style.minWidth = "";
      delete btn.dataset.origWidth;
    }
  }
}

export function isTouchPrimary() {
  return (
    window.matchMedia("(hover: none)").matches ||
    window.matchMedia("(pointer: coarse)").matches
  );
}
