// Cloudflare Worker for Faygo Connect diagnostic logs.
//
// Bindings / Variables in Cloudflare Worker Settings:
//   - LOGS_KV (KV Namespace Binding) -> stores logs in Cloudflare (no Discord/TG needed!)
//   - DISCORD_WEBHOOK (optional Secret) -> forwards .txt to Discord
//   - TG_BOT_TOKEN + TG_CHAT_ID (optional Secrets) -> forwards to Telegram
//   - REPORT_TOKEN (optional Secret) -> if set, requires X-Report-Token header on POST
//   - READ_TOKEN (optional Secret) -> if set, requires ?key=<READ_TOKEN> on GET

export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    if (request.method === "GET") {
      if (env.READ_TOKEN && url.searchParams.get("key") !== env.READ_TOKEN) {
        return new Response("Forbidden (pass ?key=...)", { status: 403 });
      }
      if (!env.LOGS_KV) {
        return new Response(
          "Worker is up. Bind a KV Namespace named LOGS_KV in Worker Settings -> Bindings to view logs here.",
          { status: 200, headers: { "Content-Type": "text/plain; charset=utf-8" } }
        );
      }

      const limit = Math.min(Number(url.searchParams.get("limit") || "15"), 50);
      const list = await env.LOGS_KV.list({ prefix: "log:", limit: 100 });
      const keys = list.keys.map((k) => k.name).sort().reverse().slice(0, limit);
      const chunks = await Promise.all(
        keys.map(async (k) => {
          const val = await env.LOGS_KV.get(k);
          return `=== ${k} ===\n${val || ""}\n`;
        })
      );
      const out = chunks.length ? chunks.join("\n") : "(no logs yet)";
      return new Response(out, {
        status: 200,
        headers: { "Content-Type": "text/plain; charset=utf-8" },
      });
    }

    if (request.method !== "POST") {
      return new Response("Method Not Allowed", { status: 405 });
    }
    if (env.REPORT_TOKEN && request.headers.get("X-Report-Token") !== env.REPORT_TOKEN) {
      return new Response("Forbidden", { status: 403 });
    }

    let data;
    try {
      data = await request.json();
    } catch {
      return new Response("Bad JSON", { status: 400 });
    }
    if (!data || data.app !== "faygo" || typeof data.report !== "string") {
      return new Response("Invalid payload", { status: 400 });
    }

    const ts = new Date().toISOString().replace(/[:.]/g, "-");
    const hwid = String(data.hwid || "unknown").replace(/[^a-zA-Z0-9_-]/g, "").slice(0, 32) || "unknown";
    const header = `faygo v${data.version || "?"} | ${data.os || "?"} | reason=${data.reason || "?"} | hwid=${hwid}`;
    const report = data.report.slice(0, 6000);
    const full = `${header}\n${report}`;

    const tasks = [];

    if (env.LOGS_KV) {
      tasks.push(
        env.LOGS_KV.put(`log:${ts}:${hwid}`, full, { expirationTtl: 60 * 60 * 24 * 7 })
      );
    }

    if (env.DISCORD_WEBHOOK) {
      const form = new FormData();
      form.append("payload_json", JSON.stringify({ content: `**${header}**` }));
      form.append("file", new Blob([report], { type: "text/plain" }), `faygo-${hwid}.txt`);
      tasks.push(fetch(env.DISCORD_WEBHOOK, { method: "POST", body: form }));
    }

    if (env.TG_BOT_TOKEN && env.TG_CHAT_ID) {
      const text = `${header}\n\n\`\`\`\n${report.slice(0, 3500)}\n\`\`\``;
      tasks.push(
        fetch(`https://api.telegram.org/bot${env.TG_BOT_TOKEN}/sendMessage`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ chat_id: env.TG_CHAT_ID, text, parse_mode: "Markdown" }),
        })
      );
    }

    if (tasks.length === 0) {
      return new Response(
        "Bind KV namespace LOGS_KV (or set DISCORD_WEBHOOK / TG_BOT_TOKEN)",
        { status: 500 }
      );
    }

    const results = await Promise.all(tasks);
    const failed = results.find((r) => r && typeof r.ok === "boolean" && !r.ok);
    if (failed) {
      return new Response(`Upstream ${failed.status}`, { status: 502 });
    }
    return new Response("ok", { status: 200 });
  },
};
