// The note to the owner when someone new downloads: who, which build, the
// counts so far, and a cat. Off unless the NOTIFY_EMAIL secret is set.
import { overLimit } from "./api.mjs";
import { counts } from "./installs.mjs";

const SITE = "https://youdahedb.dev";
// The form takes any address, so a script could send one per request. Past
// this many in a day the rest are only counted.
export const DAILY = 50;
const NAMES = { "mac-arm": "Mac (Apple silicon)", "mac-intel": "Mac (Intel)", linux: "Linux", windows: "Windows" };
const CATS = [
  ["cat-shades.jpg", "Another one. Didn't even blink."],
  ["cat-professor.jpg", "I have reviewed the data. The line goes up."],
  ["cat-beanie.jpg", "Downloaded. Very underground of them."],
];

const escape = (s) => String(s).replace(/[&<>"']/g, (c) => "&#" + c.charCodeAt(0) + ";");
const n = (v) => (v == null ? "–" : v.toLocaleString("en-US"));

export function message({ email, platform, version, count }) {
  const [cat, line] = CATS[(count.website ?? 0) % CATS.length];
  const what = (NAMES[platform] ?? platform) + ", v" + version;
  const total = count.total ?? count.website;
  const cell = (label, v) =>
    `<td style="padding:12px 0;width:33%;text-align:center;border-top:1px solid #e5e5e5"><b style="font-size:18px">${n(v)}</b><br><span style="color:#777;font-size:12px">${label}</span></td>`;
  return {
    subject: "Download #" + n(count.website) + ": " + email,
    text: [
      email + " just downloaded youdaheDB (" + what + ").",
      "",
      n(total) + " downloads and installs so far",
      "website " + n(count.website) + ", pip " + n(count.pip) + ", npm " + n(count.npm),
      "",
      line,
    ].join("\n"),
    html: `<!doctype html><html><body style="margin:0;padding:24px;background:#f6f6f5;color:#111;font-family:-apple-system,Segoe UI,Helvetica,Arial,sans-serif">
<table role="presentation" cellpadding="0" cellspacing="0" style="max-width:440px;width:100%;margin:0 auto;background:#fff;border:1px solid #e5e5e5"><tr><td colspan="3">
<img src="${SITE}/media/newsletter/${cat}" width="440" alt="A cat" style="display:block;width:100%;height:auto"></td></tr>
<tr><td colspan="3" style="padding:22px 24px">
<p style="margin:0 0 16px;font-size:15px;color:#777">${escape(line)}</p>
<p style="margin:0;font-size:46px;line-height:1;letter-spacing:-1px">${n(total)}</p>
<p style="margin:6px 0 18px;font-size:13px;color:#777">downloads and installs</p>
<p style="margin:0;font-size:15px;line-height:1.5"><b>${escape(email)}</b><br>${escape(what)}</p>
</td></tr><tr>${cell("website", count.website)}${cell("pip", count.pip)}${cell("npm", count.npm)}</tr></table>
</body></html>`,
  };
}

// services: { db, send(message) }. Never throws: the download has already
// been answered.
export async function notify({ db, send }, { email, platform, version }) {
  try {
    if (await overLimit(db, "owner-mail", DAILY, 86400)) return false;
    await send(message({ email, platform, version, count: await counts(db) }));
    return true;
  } catch (e) {
    console.error("download note not sent:", e?.message ?? e);
    return false;
  }
}
