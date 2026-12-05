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

// Pill colours for 12px text (needs 4.5:1). Light colors keep their fill with dark text; mid-tones, where neither
// black nor white reads well, get white text on a darkened fill.
const lum = (hex) => {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255).map((v) => (v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
const hex2 = (n) => Math.round(n).toString(16).padStart(2, "0");

export function pillColors(bg) {
  if ((lum(bg) + 0.05) / 0.0722 >= 6) return { bg, fg: "#111" }; // 0.0722 = lum(#111) + 0.05 (rounded)
  let c = bg;
  for (let f = 1; lum(c) > 0.183 && f > 0; f -= 0.05) c = "#" + [1, 3, 5].map((i) => hex2(parseInt(bg.slice(i, i + 2), 16) * f)).join(""); // 0.183 = white at 4.5:1
  return { bg: c, fg: "#fff" };
}

// Canonical names, same list as SECTIONS in src-tauri/src/settings.rs.
export const SECTIONS = ["Intro", "Outro", "Buildup", "Drop", "Groove", "Breakdown", "Pre-Chorus", "Post-Chorus", "Chorus", "Verse", "Bridge", "Break", "Instrumental", "Trim"];
