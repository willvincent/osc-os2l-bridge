import { expect, test } from "vitest";
import { bankNote } from "./bankNote.js";

test("bank slots map to notes 0-127", () => {
  expect([bankNote(1, 1), bankNote(1, 32), bankNote(2, 1), bankNote(2, 5), bankNote(4, 32)]).toEqual([0, 31, 32, 36, 127]);
});
