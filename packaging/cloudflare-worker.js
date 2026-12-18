// Cloudflare Worker relay for Faygo Connect diagnostic reports.
// Set Worker Secrets / Variables in Cloudflare Dashboard:
//   - DISCORD_WEBHOOK : Discord channel webhook URL (optional)
//   - TG_BOT_TOKEN    : Telegram Bot API token (optional)
//   - TG_CHAT_ID      : Telegram chat/user ID (optional)
//   - REPORT_TOKEN    : Optional shared header secret checked against X-Report-Token

export default {
  async fetch(request, env) {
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

    const header = `faygo v${data.version || "?"} | ${data.os || "?"} | reason=${data.reason || "?"} | hwid=${data.hwid || "?"}`;
    const report = data.report.slice(0, 6000);

    const tasks = [];

    if (env.DISCORD_WEBHOOK) {
      const form = new FormData();
      form.append(
        "payload_json",
        JSON.stringify({ content: `**${header}**` })
      );
      form.append(
        "file",
        new Blob([report], { type: "text/plain" }),
        `faygo-${String(data.hwid || "unknown").slice(0, 16)}.txt`
      );
      tasks.push(fetch(env.DISCORD_WEBHOOK, { method: "POST", body: form }));
    }

    if (env.TG_BOT_TOKEN && env.TG_CHAT_ID) {
      const text = `${header}\n\n\`\`\`\n${report.slice(0, 3500)}\n\`\`\``;
      tasks.push(
        fetch(`https://api.telegram.org/bot${env.TG_BOT_TOKEN}/sendMessage`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            chat_id: env.TG_CHAT_ID,
            text,
            parse_mode: "Markdown",
          }),
        })
      );
    }

    if (tasks.length === 0) {
      return new Response("No DISCORD_WEBHOOK or TG_BOT_TOKEN configured", { status: 500 });
    }

    const results = await Promise.all(tasks);
    const failed = results.find((r) => !r.ok);
    if (failed) {
      return new Response(`Upstream ${failed.status}`, { status: 502 });
    }
    return new Response("ok", { status: 200 });
  },
};
