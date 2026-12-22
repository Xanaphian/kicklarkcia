const SVG_NS = "http://www.w3.org/2000/svg";

// 24x24 grid, 1.75 stroke, round caps/joins, currentColor
const ICON_PATHS = {
  play: [
    ["polygon", { points: "6 4 20 12 6 20 6 4" }],
  ],
  pause: [
    ["line", { x1: "8", y1: "5", x2: "8", y2: "19" }],
    ["line", { x1: "16", y1: "5", x2: "16", y2: "19" }],
  ],
  previous: [
    ["polyline", { points: "15 18 9 12 15 6" }],
  ],
  next: [
    ["polyline", { points: "9 18 15 12 9 6" }],
  ],
  download: [
    ["path", { d: "M12 4v11" }],
    ["polyline", { points: "7 11 12 16 17 11" }],
    ["path", { d: "M4 20h16" }],
  ],
  trash: [
    ["polyline", { points: "3 6 5 6 21 6" }],
    ["path", { d: "M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6" }],
    ["path", { d: "M10 11v6" }],
    ["path", { d: "M14 11v6" }],
    ["path", { d: "M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2" }],
  ],
  scissors: [
    ["circle", { cx: "6", cy: "6", r: "3" }],
    ["circle", { cx: "6", cy: "18", r: "3" }],
    ["line", { x1: "20", y1: "4", x2: "8.12", y2: "15.88" }],
    ["line", { x1: "14.47", y1: "14.48", x2: "20", y2: "20" }],
    ["line", { x1: "8.12", y1: "8.12", x2: "12", y2: "12" }],
  ],
  "set-in": [
    ["line", { x1: "5", y1: "4", x2: "5", y2: "20" }],
    ["path", { d: "M9 12h10" }],
    ["polyline", { points: "13 8 9 12 13 16" }],
  ],
  "set-out": [
    ["line", { x1: "19", y1: "4", x2: "19", y2: "20" }],
    ["path", { d: "M5 12h10" }],
    ["polyline", { points: "11 8 15 12 11 16" }],
  ],
  refresh: [
    ["path", { d: "M21 12a9 9 0 1 1-2.64-6.36" }],
    ["polyline", { points: "21 3 21 9 15 9" }],
  ],
  settings: [
    ["circle", { cx: "12", cy: "12", r: "3" }],
    ["path", { d: "M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h.01a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" }],
  ],
  check: [
    ["polyline", { points: "20 6 9 17 4 12" }],
  ],
  alert: [
    ["circle", { cx: "12", cy: "12", r: "9" }],
    ["line", { x1: "12", y1: "8", x2: "12", y2: "12" }],
    ["line", { x1: "12", y1: "16", x2: "12.01", y2: "16" }],
  ],
  volume: [
    ["polygon", { points: "11 5 6 9 2 9 2 15 6 15 11 19 11 5" }],
    ["path", { d: "M15.5 8.5a5 5 0 0 1 0 7" }],
    ["path", { d: "M18.8 5.8a9 9 0 0 1 0 12.4" }],
  ],
  "volume-off": [
    ["polygon", { points: "11 5 6 9 2 9 2 15 6 15 11 19 11 5" }],
    ["line", { x1: "22", y1: "9", x2: "16", y2: "15" }],
    ["line", { x1: "16", y1: "9", x2: "22", y2: "15" }],
  ],
  more: [
    ["circle", { cx: "5", cy: "12", r: "1.2" }],
    ["circle", { cx: "12", cy: "12", r: "1.2" }],
    ["circle", { cx: "19", cy: "12", r: "1.2" }],
  ],
  close: [
    ["line", { x1: "18", y1: "6", x2: "6", y2: "18" }],
    ["line", { x1: "6", y1: "6", x2: "18", y2: "18" }],
  ],
  back: [
    ["line", { x1: "19", y1: "12", x2: "5", y2: "12" }],
    ["polyline", { points: "12 19 5 12 12 5" }],
  ],
};

export function createIcon(name, className = "icon") {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.75");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("class", className);

  const shapes = ICON_PATHS[name] || ICON_PATHS.more;
  for (const [tag, attrs] of shapes) {
    const el = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) {
      el.setAttribute(k, v);
    }
    svg.appendChild(el);
  }
  return svg;
}
