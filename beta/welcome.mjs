// The welcome email: sent once, right after someone's first download. Their
// number among all installs (website, pip and npm), then a checklist for the
// system they downloaded for.
import { overLimit } from "./api.mjs";
import { counts } from "./installs.mjs";

// The form takes any address, so these stop it being used to mail strangers.
// The sign-in codes go through the same mail account: leave room for them.
export const DAILY = 40, PER_IP = 5;
const SITE = "https://youdahedb.dev";

const HELLO = `from youdahedb import Client

db = Client.desktop()
db.upsert("tutorial", "hello", {"from": "python", "ok": True})
print(db.get_doc("tutorial", "hello"))`;
const MINE = `db.upsert("signups", "ada", {"name": "Ada", "plan": "free"})
print(db.docs("signups")["rows"])`;
const UNIX = ["mkdir my-project && cd my-project", "python3 -m venv .venv && source .venv/bin/activate", "pip install youdahedb"].join("\n");

// Each step: { do, how: [paragraph or { code }] }
const MAC = {
  name: "Mac",
  open: {
    do: "Open the app",
    how: [
      "Open the .dmg and drag youdaheDB into Applications, then double-click it there. Your Mac will block it, because I haven't paid Apple to verify it yet. Click Done.",
      "Go to System Settings → Privacy & Security, scroll down to Security, click Open Anyway, then confirm. You only do this once.",
      "On macOS 14 or older, Control-click the app and choose Open instead. If it says the app is damaged, run this in Terminal and open it again:",
      { code: "xattr -dr com.apple.quarantine /Applications/youdaheDB.app" },
    ],
  },
  install: { how: ["You need Python 3.9 or newer. In Terminal:", { code: UNIX }] },
  run: "python3 hello.py",
};
const SYSTEMS = {
  "mac-arm": MAC,
  "mac-intel": MAC,
  windows: {
    name: "Windows",
    open: {
      do: "Install and open the app",
      how: ["Run the installer. Windows may warn you, because it isn't signed yet: click More info, then Run anyway. Then open youdaheDB from the Start menu."],
    },
    install: { how: ["You need Python 3.9 or newer, from python.org. In PowerShell:", { code: "mkdir my-project; cd my-project\npy -m pip install youdahedb" }] },
    run: "py hello.py",
  },
  linux: {
    name: "Linux",
    open: {
      do: "Open the app",
      how: ["In the folder you downloaded it to, make it executable and run it:", { code: "chmod +x youdahedb-app-*.AppImage\n./youdahedb-app-*.AppImage" }],
    },
    install: { how: ["You need Python 3.9 or newer. In a new terminal:", { code: UNIX }] },
    run: "python3 hello.py",
  },
};
const TIPS = [
  ["Keep the app open while your code runs.", "The app is what runs your database."],
  ["You don't have to set anything up first.", "A collection exists as soon as you save something in it."],
  ["Searching by a field? Add an index.", 'db.create_index("signups", "plan"), then db.find("signups", "plan", "free").'],
  ["Know SQL?", "Open Query in the app and try: SELECT * FROM signups LIMIT 10"],
  ["Use Claude Code or another AI tool?", 'Tell it: "Use the youdahedb Python package and connect with Client.desktop()."'],
  ["Prefer JavaScript?", "npm install youdahedb. The app's Tutorial screen has the steps and a short video."],
];

export function steps(platform) {
  const s = SYSTEMS[platform];
  return [
    s.open,
    { do: "Install the Python package", ...s.install },
    { do: "Save this as hello.py in my-project", how: [{ code: HELLO }, "There's no port or password to fill in. Client.desktop() finds the app by itself."] },
    { do: "Run it", how: [{ code: s.run }, "It prints back what you just saved."] },
    { do: "See it in the app", how: ["Open Data and click the tutorial collection. Your hello is in there."] },
    { do: "Make it yours", how: ["Add this to the end of hello.py, with your own data, and run it again:", { code: MINE }] },
  ];
}

const escape = (s) => String(s).replace(/[&<>"']/g, (c) => "&#" + c.charCodeAt(0) + ";");
const MONO = "font-family:'Geist Mono',Menlo,Consolas,monospace;";
const LINE = "border-top:1px solid rgba(255,255,255,.08);";
const codeBox = (c) =>
  `<pre style="margin:10px 0 0;padding:12px 14px;background:#0d0d0d;border:1px solid rgba(255,255,255,.12);${MONO}font-size:12.5px;line-height:1.65;color:#fff;white-space:pre-wrap;word-break:break-word">${escape(c)}</pre>`;
const para = (p) => `<p style="margin:8px 0 0;font-size:15px;line-height:1.6;color:rgba(255,255,255,.7)">${escape(p)}</p>`;

export function message({ platform, number }) {
  const s = SYSTEMS[platform], list = steps(platform), no = "#" + number.toLocaleString("en-US");
  const ask = "What are you hoping to use it for? Just hit reply. Even one line helps, and I read all of them.";
  const why = "You're getting this because you downloaded youdaheDB. Don't want more emails? Reply \"stop\".";
  return {
    subject: "You're install " + no + ". Here's how to start",
    text: [
      "You're install " + no + ".",
      "",
      "Hey, I'm Youdahe, and I'm building youdaheDB. Thanks for trying it. Here's how to get your first project running on " + s.name + ".",
      ...list.flatMap((x, i) => ["", "[ ] " + (i + 1) + ". " + x.do, ...x.how.map((h) => (h.code ? "\n" + h.code.replace(/^(?=.)/gm, "    ") + "\n" : h))]),
      "",
      "TIPS",
      ...TIPS.map(([a, b]) => "- " + a + " " + b),
      "",
      ask,
      "",
      "Stuck? Reply here, or ask in the Discord: " + SITE + "/discord",
      "",
      "Youdahe",
      "",
      why,
    ].join("\n"),
    html: `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="color-scheme" content="dark"><style>@media(max-width:480px){.px{padding-left:18px!important;padding-right:18px!important}.no{font-size:60px!important}}</style></head>
<body bgcolor="#000000" style="margin:0;padding:0;background:#000">
<div style="display:none;max-height:0;overflow:hidden">Six steps to your first project on ${s.name}.</div>
<table role="presentation" bgcolor="#000000" width="100%" cellpadding="0" cellspacing="0" style="background:#000"><tr><td align="center" style="padding:24px 12px">
<table role="presentation" bgcolor="#000000" width="100%" cellpadding="0" cellspacing="0" style="max-width:600px;background:#000;border:1px solid rgba(255,255,255,.08);font-family:Geist,-apple-system,'Segoe UI',Helvetica,Arial,sans-serif;color:#fff">
<tr><td class="px" style="padding:18px 32px;border-bottom:1px solid rgba(255,255,255,.08);${MONO}font-size:13px;color:#fff"><img src="${SITE}/favicon-192.png" width="22" height="22" alt="" style="vertical-align:-6px;margin-right:9px;border:0">youdaheDB</td></tr>
<tr><td class="px" style="padding:36px 32px 30px">
<p style="margin:0;font-size:17px;color:rgba(255,255,255,.7)">You're install</p>
<p class="no" style="margin:4px 0 22px;font-size:84px;line-height:1;letter-spacing:-.04em;font-weight:600;color:#fff">${no}</p>
<p style="margin:0;font-size:16px;line-height:1.6;color:rgba(255,255,255,.85)">Hey, I'm Youdahe, and I'm building youdaheDB. Thanks for trying it. Here's how to get your first project running on ${s.name}.</p>
</td></tr>
${list.map((x, i) => `<tr><td class="px" style="padding:20px 32px;${LINE}"><table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="table-layout:fixed"><tr>
<td width="34" valign="top" style="width:34px;padding-top:3px"><div style="width:16px;height:16px;border:1.5px solid rgba(255,255,255,.55);font-size:0;line-height:0">&nbsp;</div></td>
<td valign="top"><p style="margin:0;font-size:17px;line-height:1.35;font-weight:600;color:#fff">${i + 1}. ${escape(x.do)}</p>${x.how.map((h) => (h.code ? codeBox(h.code) : para(h))).join("")}</td></tr></table></td></tr>`).join("\n")}
<tr><td class="px" style="padding:28px 32px 26px;${LINE}">
<p style="margin:0 0 6px;font-size:20px;font-weight:600;color:#fff">Tips</p>
${TIPS.map(([a, b]) => `<p style="margin:12px 0 0;font-size:15px;line-height:1.6;color:rgba(255,255,255,.7)"><b style="font-weight:600;color:#fff">${escape(a)}</b> ${escape(b)}</p>`).join("\n")}
</td></tr>
<tr><td class="px" style="padding:28px 32px;${LINE}">
<p style="margin:0;font-size:16px;line-height:1.6;color:#fff"><b style="font-weight:600">What are you hoping to use it for?</b> Just hit reply. Even one line helps, and I read all of them.</p>
<p style="margin:14px 0 0;font-size:15px;line-height:1.6;color:rgba(255,255,255,.7)">Stuck? Reply here, or ask in <a href="${SITE}/discord" style="color:#fff">the Discord</a>.</p>
<p style="margin:18px 0 0;font-size:15px;color:#fff">Youdahe</p>
</td></tr>
<tr><td class="px" style="padding:16px 32px;${LINE}font-size:12px;line-height:1.6;color:rgba(255,255,255,.5)">${escape(why)}</td></tr>
</table></td></tr></table></body></html>`,
  };
}

// services: { db, ip, send(message) }. Never throws: the download has already
// been answered.
export async function welcome({ db, ip, send }, { platform }) {
  try {
    if (await overLimit(db, "welcome-ip:" + ip, PER_IP, 86400)) return false;
    if (await overLimit(db, "welcome", DAILY, 86400)) return false;
    const count = await counts(db);
    await send(message({ platform, number: count.total ?? count.website }));
    return true;
  } catch (e) {
    console.error("welcome not sent:", e?.message ?? e);
    return false;
  }
}
