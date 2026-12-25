// The recipient's side: the share page, the password gate and the files.

import { sessionExpiry, signSession, verifySession, verifyPassword } from "./crypto";
import { contentSecurityPolicy, creatingPage, galleryPage, gatePage, newNonce, noticePage } from "./html";
import { ASSET_ID_RE, fileKey, isFileKind, isLive, type Manifest, ogKey, type Progress, SHARE_ID_RE } from "./manifest";
import { parseRange } from "./range";
import { type Env, loadManifest, loadManifestIndexed, loadProgress } from "./store";
import { planZip, zipPipe, zipStream } from "./zip";

const now = () => Math.floor(Date.now() / 1000);

function page(html: string, nonce: string, status = 200, extra: Record<string, string> = {}): Response {
  return new Response(html, {
    status,
    headers: {
      "Content-Type": "text/html; charset=utf-8",
      "Cache-Control": "no-store",
      "X-Robots-Tag": "noindex, nofollow",
      "Content-Security-Policy": contentSecurityPolicy(nonce),
      "Referrer-Policy": "no-referrer",
      "X-Content-Type-Options": "nosniff",
      "X-Frame-Options": "DENY",
      "Cross-Origin-Opener-Policy": "same-origin",
      // this host only: a custom domain's siblings are not ours to pin
      "Strict-Transport-Security": "max-age=31536000",
      ...extra,
    },
  });
}

export function notice(status: 404 | 410 | 500 | 405): Response {
  const nonce = newNonce();
  const [title, line, kind] =
    status === 410
      ? (["Link expired", "This link has expired. Ask the sender for a new one.", "expired"] as const)
      : status === 500
        ? (["Unavailable", "This link can’t be opened right now. Try again later.", "error"] as const)
        : status === 405
          ? (["Not allowed", "This request isn’t supported.", "error"] as const)
          : (["Link not found", "This link doesn’t exist or was stopped by the sender.", "missing"] as const);
  return page(noticePage(nonce, title, line, kind), nonce, status);
}

function fileError(status: number): Response {
  return new Response(null, {
    status,
    headers: { "X-Robots-Tag": "noindex, nofollow", "Cache-Control": "no-store" },
  });
}

export function cookieName(id: string): string {
  return `as_${id}`;
}

function readCookie(request: Request, name: string): string | null {
  const header = request.headers.get("Cookie");
  if (!header) return null;
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq < 0) continue;
    if (part.slice(0, eq).trim() === name) return part.slice(eq + 1).trim();
  }
  return null;
}

/** True when the share has no password, or the request carries a valid session. */
async function unlocked(request: Request, env: Env, id: string, m: Manifest): Promise<boolean | "no-secret"> {
  if (!m.password_hash) return true;
  if (!env.SESSION_SECRET) return "no-secret";
  const value = readCookie(request, cookieName(id));
  return value !== null && (await verifySession(env.SESSION_SECRET, id, value, now()));
}

export async function handlePublic(request: Request, env: Env, url: URL): Promise<Response> {
  const parts = url.pathname.split("/");
  // ["", "s", id, ...rest]
  const id = parts[2] ?? "";
  if (!SHARE_ID_RE.test(id)) return notice(404);
  const rest = parts.slice(3);
  const method = request.method;

  if (rest.length === 0) {
    if (method !== "GET" && method !== "HEAD") return notice(405);
    return sharePage(request, env, url, id, false);
  }
  if (rest.length === 1 && rest[0] === "") {
    return Response.redirect(`${url.origin}/s/${id}`, 308);
  }
  if (rest.length === 1 && rest[0] === "status") {
    if (method !== "GET") return fileError(405);
    return status(env, id);
  }
  if (rest.length === 1 && rest[0] === "unlock") {
    if (method !== "POST") return Response.redirect(`${url.origin}/s/${id}`, 303);
    return unlock(request, env, url, id);
  }
  if (rest.length === 1 && rest[0] === "og.jpg") {
    if (method !== "GET" && method !== "HEAD") return fileError(405);
    return serveOg(request, env, id);
  }
  if (rest.length === 1 && rest[0] === "zip") {
    if (method !== "GET" && method !== "HEAD") return fileError(405);
    return serveZip(request, env, id);
  }
  if (rest.length === 3 && rest[0] === "f") {
    if (method !== "GET" && method !== "HEAD") return fileError(405);
    return serveFile(request, env, id, rest[1]!, rest[2]!);
  }
  return notice(404);
}

/**
 * A share atlas is still creating: its progress (written every few seconds),
 * or a bare marker when only files are there yet.
 */
async function creating(env: Env, id: string): Promise<Progress | "unknown" | null> {
  const p = await loadProgress(env.SHARES, id);
  if (p) return p;
  const listed = await env.SHARES.list({ prefix: `s/${id}/`, limit: 1 });
  return listed.objects.length > 0 ? "unknown" : null;
}

/** What the "being created" page polls. `ready` → load the gallery. */
async function status(env: Env, id: string): Promise<Response> {
  const headers = { "Content-Type": "application/json", "Cache-Control": "no-store", "X-Robots-Tag": "noindex, nofollow" };
  const m = await loadManifest(env.SHARES, id);
  if (m) return new Response(JSON.stringify({ ready: isLive(m, now()) }), { headers });
  const p = await creating(env, id);
  if (!p) return new Response(JSON.stringify({ gone: true }), { status: 404, headers });
  if (p !== "unknown" && !isLive(p, now())) return new Response(JSON.stringify({ gone: true }), { status: 410, headers });
  return new Response(JSON.stringify(progressView(p)), { headers });
}

/** The numbers the page shows; a report older than a minute means atlas paused. */
function progressView(p: Progress | "unknown") {
  if (p === "unknown") return { ready: false };
  const stale = now() - p.updated_at > 60;
  return {
    ready: false,
    count: p.count,
    done: p.done_bytes,
    total: p.total_bytes,
    eta_s: stale ? null : p.eta_s,
    paused: stale,
  };
}

async function sharePage(request: Request, env: Env, url: URL, id: string, wrong: boolean): Promise<Response> {
  const m = await loadManifest(env.SHARES, id);
  if (!m) {
    const p = await creating(env, id);
    if (!p) return notice(404);
    if (p !== "unknown" && !isLive(p, now())) return notice(410);
    const nonce = newNonce();
    return page(creatingPage(nonce, id, p === "unknown" ? "" : p.title, progressView(p)), nonce, 202);
  }
  if (!isLive(m, now())) return notice(410);
  const access = await unlocked(request, env, id, m);
  if (access === "no-secret") return notice(500);
  const nonce = newNonce();
  if (!access) return page(gatePage(nonce, id, m, wrong, url.origin), nonce, wrong ? 403 : 200);
  return page(galleryPage({ nonce, id, manifest: m, previewOrigin: url.origin }), nonce);
}

/**
 * The link preview chat apps show, for anyone with the link: atlas renders a
 * password share's without its photo. Its URL carries its version, so a
 * cache never shows an old one for a renamed album.
 */
async function serveOg(request: Request, env: Env, id: string): Promise<Response> {
  const m = await loadManifest(env.SHARES, id);
  if (!m || !isLive(m, now()) || !m.og) return fileError(404);
  const head = request.method === "HEAD";
  const obj = head ? await env.SHARES.head(ogKey(id)) : await env.SHARES.get(ogKey(id));
  if (!obj) return fileError(404);
  const headers = new Headers({
    "Content-Type": "image/jpeg",
    "Content-Length": String(obj.size),
    "Cache-Control": "public, max-age=3600",
    "X-Robots-Tag": "noindex, nofollow",
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    ETag: obj.httpEtag,
  });
  return new Response(head ? null : (obj as R2ObjectBody).body, { status: 200, headers });
}

async function unlock(request: Request, env: Env, url: URL, id: string): Promise<Response> {
  const m = await loadManifest(env.SHARES, id);
  if (!m) return notice(404);
  const t = now();
  if (!isLive(m, t)) return notice(410);
  const back = `${url.origin}/s/${id}`;
  if (!m.password_hash) return Response.redirect(back, 303);
  if (!env.SESSION_SECRET) return notice(500);

  // the id is the capability, the password a second lock: guessing it is
  // slowed per address and per share before any PBKDF2 work is done
  if (!(await allowTry(request, env, id))) {
    const nonce = newNonce();
    return page(gatePage(nonce, id, m, "limited", url.origin), nonce, 429, { "Retry-After": "60" });
  }

  let password = "";
  try {
    const form = await request.formData();
    const v = form.get("password");
    if (typeof v === "string") password = v;
  } catch {
    // Not a form: treated as a wrong password.
  }
  if (!password || password.length > 1024 || !(await verifyPassword(password, m.password_hash))) {
    const nonce = newNonce();
    return page(gatePage(nonce, id, m, true, url.origin), nonce, 403);
  }

  const expiry = sessionExpiry(m.expires_at, t);
  const value = await signSession(env.SESSION_SECRET, id, expiry);
  const cookie = `${cookieName(id)}=${value}; Max-Age=${expiry - t}; Path=/s/${id}; HttpOnly; Secure; SameSite=Lax`;
  return new Response(null, {
    status: 303,
    headers: {
      Location: back,
      "Set-Cookie": cookie,
      "Cache-Control": "no-store",
      "X-Robots-Tag": "noindex, nofollow",
    },
  });
}

/** A password try is allowed by both rate limits (each skipped when not bound). */
async function allowTry(request: Request, env: Env, id: string): Promise<boolean> {
  const address = request.headers.get("CF-Connecting-IP") ?? "";
  if (env.UNLOCK_LIMIT && !(await env.UNLOCK_LIMIT.limit({ key: `${id}:${address}` })).success) return false;
  if (env.UNLOCK_LIMIT_SHARE && !(await env.UNLOCK_LIMIT_SHARE.limit({ key: id })).success) return false;
  return true;
}

/** `attachment` with an ASCII fallback and the exact name per RFC 5987/6266. */
export function contentDisposition(name: string): string {
  const ascii = name.replace(/[^\x20-\x7e]/g, "_").replace(/["\\]/g, "_") || "download";
  const encoded = encodeURIComponent(name).replace(
    /['()*]/g,
    (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`,
  );
  return `attachment; filename="${ascii}"; filename*=UTF-8''${encoded}`;
}

function etagMatches(header: string | null, etag: string): boolean {
  if (!header) return false;
  if (header.trim() === "*") return true;
  const strip = (t: string) => t.trim().replace(/^W\//, "");
  return header.split(",").some((t) => strip(t) === strip(etag));
}

async function serveFile(request: Request, env: Env, id: string, kind: string, asset: string): Promise<Response> {
  if (!isFileKind(kind) || !ASSET_ID_RE.test(asset)) return fileError(404);
  const indexed = await loadManifestIndexed(env.SHARES, id);
  if (!indexed || !isLive(indexed.manifest, now())) return fileError(404);
  const m = indexed.manifest;
  const access = await unlocked(request, env, id, m);
  if (access === "no-secret") return fileError(500);
  if (!access) return fileError(404);
  const item = indexed.itemById.get(asset);
  if (!item) return fileError(404);
  // Never an original on a share without downloads, whatever is in the bucket.
  if (kind === "o" && m.allow_download !== true) return fileError(403);

  const key = fileKey(id, kind, asset);
  const isHead = request.method === "HEAD";
  const ifNoneMatch = request.headers.get("If-None-Match");
  const rawRange = request.headers.get("Range");

  const makeHeaders = (meta: { httpEtag: string; httpMetadata?: { contentType?: string } }) => {
    const h = new Headers({
      "Cache-Control": "private, max-age=86400",
      "X-Robots-Tag": "noindex, nofollow",
      "X-Content-Type-Options": "nosniff",
      "Content-Security-Policy": "default-src 'none'; sandbox",
      "Referrer-Policy": "no-referrer",
      "Accept-Ranges": "bytes",
      ETag: meta.httpEtag,
    });
    if (kind === "o") {
      h.set("Content-Type", meta.httpMetadata?.contentType || "application/octet-stream");
      h.set("Content-Disposition", contentDisposition(item.name));
    } else {
      h.set("Content-Type", meta.httpMetadata?.contentType || (kind === "t" ? "image/webp" : item.view));
    }
    return h;
  };

  // Fast path: standard full-body GET with no conditional or Range header needs only 1 R2 GET.
  if (!isHead && !ifNoneMatch && !rawRange) {
    const obj = await env.SHARES.get(key);
    if (!obj) return fileError(404);
    const headers = makeHeaders(obj);
    headers.set("Content-Length", String(obj.size));
    return new Response(obj.body, { status: 200, headers });
  }

  const head = await env.SHARES.head(key);
  if (!head) return fileError(404);
  const headers = makeHeaders(head);

  if (etagMatches(ifNoneMatch, head.httpEtag)) {
    return new Response(null, { status: 304, headers });
  }

  const size = head.size;
  // A Range is honoured only while the file is unchanged (If-Range with an ETag).
  const ifRange = request.headers.get("If-Range");
  const rangeHeader = ifRange && !etagMatches(ifRange, head.httpEtag) ? null : rawRange;
  const range = parseRange(rangeHeader, size);

  if (range === "unsatisfiable") {
    headers.set("Content-Range", `bytes */${size}`);
    headers.delete("Content-Type");
    headers.delete("Content-Disposition");
    return new Response(null, { status: 416, headers });
  }

  if (range) {
    headers.set("Content-Range", `bytes ${range.offset}-${range.offset + range.length - 1}/${size}`);
    headers.set("Content-Length", String(range.length));
    if (isHead) return new Response(null, { status: 206, headers });
    const obj = await env.SHARES.get(key, { range });
    if (!obj) return fileError(404);
    return new Response(obj.body, { status: 206, headers });
  }

  headers.set("Content-Length", String(size));
  if (isHead) return new Response(null, { status: 200, headers });
  const obj = await env.SHARES.get(key);
  if (!obj) return fileError(404);
  return new Response(obj.body, { status: 200, headers });
}

/** "Lake Weekend.zip"; the title without characters no file system takes. */
export function zipName(title: string): string {
  const stem = title.replace(/[\u0000-\u001f\u007f/\\:*?"<>|]/g, " ").replace(/\s+/g, " ").trim().replace(/^\.+/, "");
  return `${stem || "Shared photos"}.zip`;
}

/**
 * Every original of the share as one ZIP, built while it streams: one R2
 * read at a time, STORE, CRC-32 on the way through. The sizes come from a
 * listing of `o/`, so the length is exact and browsers show progress.
 */
async function serveZip(request: Request, env: Env, id: string): Promise<Response> {
  const m = await loadManifest(env.SHARES, id);
  if (!m || !isLive(m, now())) return fileError(404);
  const access = await unlocked(request, env, id, m);
  if (access === "no-secret") return fileError(500);
  if (!access) return fileError(404);
  if (m.allow_download !== true) return fileError(403);

  const prefix = `s/${id}/o/`;
  const sizes = new Map<string, number>();
  let cursor: string | undefined;
  do {
    const page = await env.SHARES.list({ prefix, limit: 1000, cursor });
    for (const o of page.objects) sizes.set(o.key.slice(prefix.length), o.size);
    cursor = page.truncated ? page.cursor : undefined;
  } while (cursor);
  const items = m.items.filter((it) => sizes.has(it.id));
  if (items.length === 0) return fileError(404);

  const plan = planZip(
    items.map((it) => ({ name: it.name, size: sizes.get(it.id)!, mtime: it.taken ?? m.created_at, crc: it.crc32 })),
  );
  const headers = new Headers({
    "Content-Type": "application/zip",
    "Content-Disposition": contentDisposition(zipName(m.title)),
    "Content-Length": String(plan.size),
    "Cache-Control": "private, no-store",
    "X-Robots-Tag": "noindex, nofollow",
    "X-Content-Type-Options": "nosniff",
    "Content-Security-Policy": "default-src 'none'; sandbox",
    "Referrer-Policy": "no-referrer",
  });
  if (request.method === "HEAD") return new Response(null, { status: 200, headers });

  const open = async (i: number) => {
    const obj = await env.SHARES.get(fileKey(id, "o", items[i]!.id));
    return obj ? (obj.body as ReadableStream<Uint8Array>) : null;
  };
  // atlas sends every original's CRC: the bytes go from R2 to the recipient
  // untouched; without them (older shares) they are checksummed on the way
  if (typeof FixedLengthStream === "function" && plan.entries.every((e) => e.crc !== undefined)) {
    const fixed = new FixedLengthStream(plan.size);
    zipPipe(plan, open, fixed.writable).catch((e) => console.error("zip failed", id, e));
    return new Response(fixed.readable, { status: 200, headers });
  }
  const zip = zipStream(plan, open);
  // On Cloudflare a streamed body keeps its Content-Length only through a
  // FixedLengthStream; elsewhere (tests) the stream is sent as is.
  if (typeof FixedLengthStream === "function") {
    const fixed = new FixedLengthStream(plan.size);
    zip.pipeTo(fixed.writable).catch((e) => console.error("zip failed", id, e));
    return new Response(fixed.readable, { status: 200, headers });
  }
  return new Response(zip, { status: 200, headers });
}
