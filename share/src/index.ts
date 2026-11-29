// atlas-share: serves Atlas share links from R2. See ../CONTRACT.md.

import { handleAdmin } from "./admin";
import { handlePublic, notice } from "./public";
import { type Env, sweep } from "./store";

function tooManyRequests(api: boolean): Response {
  const headers = {
    "Retry-After": "60",
    "Cache-Control": "no-store",
    "X-Robots-Tag": "noindex, nofollow",
    "Content-Type": api ? "application/json; charset=utf-8" : "text/plain; charset=utf-8",
  };
  return new Response(api ? JSON.stringify({ error: "rate limit exceeded" }) : "Too many requests. Try again shortly.\n", {
    status: 429,
    headers,
  });
}

async function withinLimits(request: Request, env: Env, isApi: boolean): Promise<boolean> {
  if (isApi) {
    if (env.ADMIN_LIMIT_GLOBAL) {
      const { success } = await env.ADMIN_LIMIT_GLOBAL.limit({ key: "admin:global" });
      if (!success) return false;
    }
    return true;
  }
  const ip = request.headers.get("CF-Connecting-IP") ?? "unknown";
  if (env.PUBLIC_LIMIT) {
    const { success } = await env.PUBLIC_LIMIT.limit({ key: `pub:${ip}` });
    if (!success) return false;
  }
  if (env.PUBLIC_LIMIT_GLOBAL) {
    const { success } = await env.PUBLIC_LIMIT_GLOBAL.limit({ key: "pub:global" });
    if (!success) return false;
  }
  return true;
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    try {
      if (url.pathname === "/api" || url.pathname.startsWith("/api/")) {
        if (!(await withinLimits(request, env, true))) return tooManyRequests(true);
        return await handleAdmin(request, env, url);
      }
      if (url.pathname.startsWith("/s/")) {
        if (!(await withinLimits(request, env, false))) return tooManyRequests(false);
        return await handlePublic(request, env, url);
      }
      if (url.pathname === "/favicon.ico") return new Response(null, { status: 204 });
      if (url.pathname === "/robots.txt")
        return new Response("User-agent: *\nDisallow: /\n", {
          headers: { "Content-Type": "text/plain; charset=utf-8", "X-Robots-Tag": "noindex, nofollow" },
        });
      return notice(404);
    } catch (e) {
      console.error("request failed", url.pathname, e);
      if (url.pathname.startsWith("/api/"))
        return new Response(JSON.stringify({ error: "internal error" }), {
          status: 500,
          headers: { "Content-Type": "application/json; charset=utf-8" },
        });
      return notice(500);
    }
  },

  async scheduled(_controller: ScheduledController, env: Env, ctx: ExecutionContext): Promise<void> {
    ctx.waitUntil(
      sweep(env.SHARES, Math.floor(Date.now() / 1000)).then(
        (r) => console.log(`sweep: ${r.checked} shares checked, ${r.deleted.length} deleted`),
        (e) => console.error("sweep failed", e),
      ),
    );
  },
} satisfies ExportedHandler<Env>;
