// djay Pro's default section colors; users can customise them in djay and we cannot read that, so these are defaults only.
const COLORS = {
  intro: "#0c7af9", outro: "#0c7af9", verse: "#039771", "pre-chorus": "#c26401", chorus: "#d2466e",
  "post-chorus": "#b455ad", bridge: "#9369bc", break: "#708195", instrumental: "#16a0c0", groove: "#07a5a7",
  breakdown: "#877f5e", buildup: "#e27d0b", drop: "#694dfd", trim: "#7f7f86",
};

export function sectionColor(name) {
  return COLORS[String(name ?? "").trim().toLowerCase()];
}
