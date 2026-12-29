// Shell's own first hash segments (CONTRACT.md §5.1).

export const SHELL_OWN_SEGMENTS: ReadonlySet<string> = new Set([
  "devices",
  "locations",
  "updates",
]);

/** Extract the first path segment after `#/` (empty string for `""`, `"#"`, `"#/"`). */
export function firstHashSegment(hash: string): string {
  const withoutQuery = hash.split("?")[0] ?? "";
  const trimmed = withoutQuery.replace(/^#\/?/, "");
  if (!trimmed) return "";
  return trimmed.split("/")[0] ?? "";
}

/**
 * While module discovery is pending, claim an empty hash (`""` or `"#"`) and any
 * hash whose first segment is not one of the shell's own (`devices`, `locations`,
 * `updates`). `#/` stays Overview and is not claimed.
 */
export function pendingClaimsHash(hash: string): boolean {
  if (hash === "" || hash === "#") return true;
  const withoutQuery = hash.split("?")[0] ?? "";
  if (withoutQuery === "#/" || withoutQuery === "#") return false;
  const seg = firstHashSegment(hash);
  if (!seg) return false;
  return !SHELL_OWN_SEGMENTS.has(seg);
}
