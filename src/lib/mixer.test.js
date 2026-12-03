import { describe, expect, it } from "vitest";
import { mixerOrder, pct } from "./mixer.js";

describe("mixer helpers", () => {
  it("formats levels as clamped percents, dash when unknown", () => {
    expect([pct(0), pct(0.504), pct(1), pct(1.4), pct(-1), pct(null), pct(undefined)]).toEqual(["0%", "50%", "100%", "100%", "0%", "-", "-"]);
  });
  it("orders channels like the hardware", () => {
    expect(mixerOrder(4)).toEqual([3, 1, 2, 4]);
    expect(mixerOrder(2)).toEqual([1, 2]);
  });
});
