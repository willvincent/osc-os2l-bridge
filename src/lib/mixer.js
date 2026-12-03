/** 0..1 -> whole percent, clamped; "-" while unknown. */
export const pct = (l) => (l == null ? "-" : `${Math.round(Math.min(1, Math.max(0, l)) * 100)}%`);

/** Deck numbers in the physical mixer's channel order: 3 1 2 4 with four decks, 1 2 with two. */
export const mixerOrder = (decks) => (decks >= 4 ? [3, 1, 2, 4] : [1, 2]);
