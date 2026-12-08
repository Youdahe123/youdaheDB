// Signed unsubscribe links. The token is an HMAC of the lowercased address,
// so a link only works for the address it was sent to and can't be guessed.
//   UNSUB_SECRET  set with `supabase secrets set`, never committed

const SECRET = Deno.env.get("UNSUB_SECRET") ?? "";
const SITE = Deno.env.get("SITE_URL") ?? "https://youdahedb.dev";
const FN = (Deno.env.get("SUPABASE_URL") ?? "").replace(/\/+$/, "") + "/functions/v1/unsubscribe";

async function hmac(text: string): Promise<string> {
  const key = await crypto.subtle.importKey("raw", new TextEncoder().encode(SECRET),
    { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const sig = new Uint8Array(await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(text)));
  return btoa(String.fromCharCode(...sig)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export async function unsubToken(email: string) { return hmac(email.trim().toLowerCase()); }

export async function verifyUnsub(email: string, token: string) {
  if (!SECRET || !email || !token) return false;
  const want = await unsubToken(email);
  if (want.length !== token.length) return false;
  let diff = 0;
  for (let i = 0; i < want.length; i++) diff |= want.charCodeAt(i) ^ token.charCodeAt(i);
  return diff === 0;
}

// The page people click from the footer, and the one-click URL for the header.
export async function unsubLinks(email: string) {
  const q = `e=${encodeURIComponent(email)}&t=${await unsubToken(email)}`;
  return { page: `${SITE}/unsubscribe.html?${q}`, oneClick: `${FN}?${q}` };
}

// Headers Gmail and Yahoo look for on bulk mail (RFC 2369 + RFC 8058).
export async function unsubHeaders(email: string) {
  const { oneClick } = await unsubLinks(email);
  return {
    "List-Unsubscribe": `<${oneClick}>, <mailto:youdaheasfaw@gmail.com?subject=Unsubscribe>`,
    "List-Unsubscribe-Post": "List-Unsubscribe=One-Click",
  };
}
