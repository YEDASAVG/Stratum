/**
 * Server-side proxy from the dashboard to the Stratum API.
 *
 * The browser only ever talks to the dashboard (same origin, `/api/...`).
 * This handler forwards the few calls the dashboard makes to
 * `${API_INTERNAL_URL}/api/...`, so the API address is decided by the
 * dashboard server at request time, not baked into the browser bundle at
 * build time. That is what lets the dashboard work when opened from another
 * machine, and lets one image run on any host.
 *
 * Only the routes the dashboard uses are forwarded (see ROUTES). Everything
 * else, including log ingestion, gets a 404 or 405 and never reaches the API.
 *
 * Environment (all read per request, on the server only):
 * - API_INTERNAL_URL      where the dashboard server reaches the API.
 *                         Default http://localhost:3000 (for `pnpm dev`).
 *                         Docker Compose sets http://api:3000.
 * - LOGAI_API_KEY         if set, sent to the API as the X-API-Key header.
 *                         It never reaches the browser.
 * - API_PROXY_TIMEOUT_MS  how long to wait for the API to start answering.
 *                         Default 120000 (chat answers from a local model
 *                         can be slow).
 */

import type { NextRequest } from "next/server"

export const dynamic = "force-dynamic"
export const runtime = "nodejs"

const DEFAULT_API_INTERNAL_URL = "http://localhost:3000"
const DEFAULT_TIMEOUT_MS = 120_000
const MAX_BODY_BYTES = 64 * 1024

// The only API calls the dashboard makes (see src/lib/api.ts).
// Keys are normalised paths under /api; values are the allowed methods.
// The upstream URL is built from the key, never from the raw request path.
const ROUTES = new Map<string, readonly string[]>([
  ["logs/recent", ["GET"]],
  ["search", ["GET"]],
  ["stats", ["GET"]],
  ["anomalies", ["GET"]],
  ["services", ["GET"]],
  ["chat", ["POST"]],
])

// Response headers that describe one network hop, or that no longer match
// the body because fetch already decompressed it.
const DROP_RESPONSE = new Set([
  "connection",
  "keep-alive",
  "proxy-authenticate",
  "proxy-connection",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
  "content-encoding",
  "content-length",
])

function upstreamBase(): string {
  const raw = process.env.API_INTERNAL_URL?.trim() || DEFAULT_API_INTERNAL_URL
  return raw.replace(/\/+$/, "")
}

function timeoutMs(): number {
  const parsed = Number(process.env.API_PROXY_TIMEOUT_MS)
  return Number.isFinite(parsed) && parsed > 0 ? parsed : DEFAULT_TIMEOUT_MS
}

function jsonError(
  status: number,
  error: string,
  headers?: HeadersInit
): Response {
  return Response.json({ error }, { status, headers })
}

/**
 * Turn the raw request path into a route key such as "logs/recent", or null
 * if it is not a clean path. Percent-encoding is decoded (several times, to
 * undo double encoding), backslashes and encoded slashes count as
 * separators, empty and "." segments are dropped, ".." removes the previous
 * segment, and case is ignored. The result is only ever used to look up
 * ROUTES, so a path that normalises to anything else is simply not found.
 */
function routeKey(rawPathname: string): string | null {
  let path = rawPathname
  for (let i = 0; i < 3; i++) {
    let decoded: string
    try {
      decoded = decodeURIComponent(path)
    } catch {
      return null
    }
    if (decoded === path) break
    path = decoded
  }
  if (path.includes("%") || path.includes("\0")) return null

  const segments: string[] = []
  for (const segment of path.toLowerCase().split(/[/\\]+/)) {
    if (segment === "" || segment === ".") continue
    if (segment === "..") {
      segments.pop()
      continue
    }
    segments.push(segment)
  }
  if (segments[0] !== "api") return null
  return segments.slice(1).join("/")
}

/** Read the request body, giving up once it passes MAX_BODY_BYTES. */
async function readLimitedBody(
  request: NextRequest
): Promise<ArrayBuffer | "too-large"> {
  const declared = Number(request.headers.get("content-length"))
  if (Number.isFinite(declared) && declared > MAX_BODY_BYTES) {
    return "too-large"
  }
  if (!request.body) return new ArrayBuffer(0)

  const reader = request.body.getReader()
  const chunks: Uint8Array[] = []
  let total = 0
  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    total += value.byteLength
    if (total > MAX_BODY_BYTES) {
      await reader.cancel()
      return "too-large"
    }
    chunks.push(value)
  }
  const body = new Uint8Array(total)
  let offset = 0
  for (const chunk of chunks) {
    body.set(chunk, offset)
    offset += chunk.byteLength
  }
  return body.buffer as ArrayBuffer
}

function buildResponseHeaders(incoming: Headers): Headers {
  const headers = new Headers()
  incoming.forEach((value, key) => {
    if (DROP_RESPONSE.has(key.toLowerCase())) return
    headers.append(key, value)
  })
  return headers
}

async function proxy(request: NextRequest): Promise<Response> {
  // Use the path exactly as the browser sent it, before any routing.
  const key = routeKey(new URL(request.url).pathname)
  const allowed = key === null ? undefined : ROUTES.get(key)
  if (!key || !allowed) {
    return jsonError(404, "Not found")
  }
  if (!allowed.includes(request.method)) {
    return jsonError(405, "Method not allowed", { Allow: allowed.join(", ") })
  }

  const target = new URL(`${upstreamBase()}/api/${key}`)
  target.search = request.nextUrl.search

  // Forward only what the API needs. The key comes from the server env, so
  // a browser can never pick its own.
  const headers = new Headers({ Accept: "application/json" })
  const apiKey = process.env.LOGAI_API_KEY
  if (apiKey) headers.set("X-API-Key", apiKey)

  let body: ArrayBuffer | undefined
  if (request.method === "POST") {
    const read = await readLimitedBody(request)
    if (read === "too-large") {
      return jsonError(
        413,
        `Request body is larger than ${MAX_BODY_BYTES / 1024} KB`
      )
    }
    body = read
    headers.set(
      "Content-Type",
      request.headers.get("content-type") || "application/json"
    )
  }

  // The timeout covers waiting for the API to start answering. The upstream
  // call also stops if the browser goes away.
  const timeout = new AbortController()
  const timer = setTimeout(() => timeout.abort(), timeoutMs())
  const signal = AbortSignal.any([request.signal, timeout.signal])

  let upstream: Response
  try {
    upstream = await fetch(target, {
      method: request.method,
      headers,
      body,
      redirect: "manual",
      cache: "no-store",
      signal,
    })
  } catch (err) {
    if (timeout.signal.aborted) {
      console.error(`[api proxy] ${request.method} ${target} timed out`)
      return jsonError(504, "The Stratum API took too long to respond")
    }
    if (request.signal.aborted) {
      // The browser disconnected. Nobody is waiting for this response.
      return new Response(null, { status: 499 })
    }
    console.error(`[api proxy] ${request.method} ${target} failed:`, err)
    return jsonError(502, "The Stratum API is unreachable")
  } finally {
    clearTimeout(timer)
  }

  return new Response(upstream.body, {
    status: upstream.status,
    statusText: upstream.statusText,
    headers: buildResponseHeaders(upstream.headers),
  })
}

export {
  proxy as GET,
  proxy as POST,
  proxy as PUT,
  proxy as PATCH,
  proxy as DELETE,
  proxy as HEAD,
  proxy as OPTIONS,
}
