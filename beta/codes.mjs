// Permanent beta access codes: YDB-XXXX-XXXX-XXXX-XXXX, 16 Crockford base32
// characters (80 bits). Shared by the Worker and the Node sender script, so it
// uses only globalThis.crypto.subtle.

// Uppercase, drop spaces, dashes and the YDB prefix, and fold the look-alikes
// I/L to 1 and O to 0. Returns "" when the rest isn't 16 Crockford characters.
export function canonicalCode(s) {
  if (typeof s !== "string" || s.length > 64) return "";
  let c = s.toUpperCase().replace(/[\s-]+/g, "");
  if (c.length === 19 && c.startsWith("YDB")) c = c.slice(3);
  c = c.replace(/[IL]/g, "1").replace(/O/g, "0");
  return /^[0-9A-HJKMNP-TV-Z]{16}$/.test(c) ? c : "";
}

// Lowercase hex SHA-256 of the canonical code, or "" when it is malformed.
export async function hashCode(s) {
  const c = canonicalCode(s);
  if (!c) return "";
  const bytes = await globalThis.crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(c),
  );
  return Array.from(new Uint8Array(bytes), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
}
