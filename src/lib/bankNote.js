/** MIDI note of autoloop `slot` (1-32) in bank `bank` (1-4): bank 1 is notes 0-31, bank 4 is 96-127. */
export const bankNote = (bank, slot) => (bank - 1) * 32 + (slot - 1);
