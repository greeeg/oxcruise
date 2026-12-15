const numberFormat = new Intl.NumberFormat("en-GB");

/** Format a number using en-GB grouping (e.g. `41207` → `"41,207"`). */
export function formatNumber(n: number): string {
  return numberFormat.format(n);
}
