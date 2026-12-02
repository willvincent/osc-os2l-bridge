/** Keeps only dismissals whose notice is still showing, so a notice that clears and comes back is shown again. */
export function pruneDismissed(dismissed, activeKeys) {
  const keep = [...dismissed].filter((k) => activeKeys.includes(k));
  return keep.length === dismissed.size ? dismissed : new Set(keep);
}
