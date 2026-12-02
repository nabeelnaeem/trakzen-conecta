import type { Account } from "../../lib/types";

// Picked to stay apart from each other and from the blue used for the open
// and selected rows, in both light and dark themes.
const COLORS = ["#e11d48", "#16a34a", "#d97706", "#7c3aed", "#0891b2", "#db2777", "#65a30d", "#ea580c"];

export interface AccountTag {
  color: string;
  label: string;
}

/** Colour and short name per account, for telling them apart in the unified inbox. */
export function accountTags(accounts: Account[]): Map<number, AccountTag> {
  const local = (e: string) => e.split("@")[0];
  const counts = new Map<string, number>();
  for (const a of accounts) counts.set(local(a.email), (counts.get(local(a.email)) ?? 0) + 1);
  return new Map(
    accounts.map((a, i) => [
      a.id,
      {
        color: COLORS[i % COLORS.length],
        label: counts.get(local(a.email))! > 1 ? a.email : local(a.email),
      },
    ]),
  );
}
