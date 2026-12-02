import { describe, expect, test } from "vitest";
import { addrError, portError, validate, DEFAULTS } from "./validate.js";

describe("validate", () => {
  test("ports", () => {
    for (const ok of [1, 8000, 65535, "9000"]) expect(portError(ok)).toBe("");
    for (const bad of [0, 65536, 1.5, null, "", "x", -1]) expect(portError(bad)).not.toBe("");
  });
  test("addresses", () => {
    for (const ok of ["host:5000", "192.168.1.20:5000", "[::1]:8000", "[fe80::1%4]:5000", "[2001:db8::ff00:42:8329]:1", "[::ffff:1.2.3.4]:9", " h:1 "]) expect(addrError(ok), ok).toBe("");
    for (const bad of ["", "host", "host:0", "host:65536", ":5000", "fe80::1:5000", "[::1]", "[fe80::1%en0]:5000", "[fe80::1%99999999999]:5", "[1:2:3]:5", "[::1:::2]:5", "h:x"]) expect(addrError(bad), bad).not.toBe("");
  });
  test("settings", () => {
    expect(validate(DEFAULTS)).toEqual({});
    expect(validate({ ...DEFAULTS, decks: 3 }).decks).toBeTruthy();
    expect(validate({ ...DEFAULTS, target: "manual" }).manualAddr).toBeTruthy();
    expect(validate({ ...DEFAULTS, target: "auto", manualAddr: "junk" })).toEqual({});
  });
});
