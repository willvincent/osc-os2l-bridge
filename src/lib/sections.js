// Defaults are djay Pro's default section colors. Colors the user customised in djay come from djay's
// preferences (read by the backend) and are passed in as `overrides` (section name -> "#rrggbb").
const COLORS = {
  intro: "#0c7af9", outro: "#0c7af9", verse: "#039771", "pre-chorus": "#c26401", chorus: "#d2466e",
  "post-chorus": "#b455ad", bridge: "#9369bc", break: "#708195", instrumental: "#16a0c0", groove: "#07a5a7",
  breakdown: "#877f5e", buildup: "#e27d0b", drop: "#694dfd", trim: "#7f7f86",
};

export function sectionColor(name, overrides) {
  const key = String(name ?? "").trim().toLowerCase();
  for (const [k, v] of Object.entries(overrides ?? {})) if (k.toLowerCase() === key) return v;
  return COLORS[key];
}

// "#rrggbb" -> "rgba(r, g, b, a)"; undefined for anything else (so unknown sections get no tint).
export function withAlpha(hex, a) {
  if (!/^#[0-9a-f]{6}$/i.test(hex ?? "")) return undefined;
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));
  return `rgba(${r}, ${g}, ${b}, ${a})`;
}

// Pill text: white unless it would have under 3:1 contrast (WCAG large-text minimum), then near-black.
export function textColor(bg) {
  const [r, g, b] = [1, 3, 5]
    .map((i) => parseInt(bg.slice(i, i + 2), 16) / 255)
    .map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  const l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  return 1.05 / (l + 0.05) >= 3 ? "#fff" : "#111";
}

// Canonical names, same list as SECTIONS in src-tauri/src/settings.rs.
export const SECTIONS = ["Intro", "Outro", "Buildup", "Drop", "Groove", "Breakdown", "Pre-Chorus", "Post-Chorus", "Chorus", "Verse", "Bridge", "Break", "Instrumental", "Trim"];
