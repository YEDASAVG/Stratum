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
 * Requests from other websites are refused (Sec-Fetch-Site and JSON checks),
 * and DASHBOARD_ALLOWED_HOSTS can pin the accepted Host names.
 *
 * Environment (all read per request, on the server only):
 * - API_INTERNAL_URL         where the dashboard server reaches the API.
 *                            Default http://localhost:3000 (for `pnpm dev`).
 *                            Docker Compose sets http://api:3000.
 * - LOGAI_API_KEY            if set, sent to the API as the X-API-Key header.
 *                            It never reaches the browser.
 * - API_PROXY_TIMEOUT_MS     how long to wait for the full API answer.
 *                            Default and maximum 300000 (the limit of
 *                            Node's built-in fetch), because chat answers
 *                            from a local model on CPU can be slow.
 * - DASHBOARD_ALLOWED_HOSTS  optional comma list of host names (with an
 *                            optional :port) the dashboard is opened by.
 *                            Other Host headers get 403. Unset allows all.
 */

import type { NextRequest } from "next/server"

export const dynamic = "force-dynamic"
export const runtime = "nodejs"

const DEFAULT_API_INTERNAL_URL = "http://localhost:3000"
const DEFAULT_TIMEOUT_MS = 300_000
// Node's built-in fetch gives up waiting for headers or body after 300s no
// matter what we ask, so a longer setting could never work.
const MAX_TIMEOUT_MS = 300_000
const MAX_REQUEST_BYTES = 64 * 1024
const MAX_RESPONSE_BYTES = 10 * 1024 * 1024
// Statuses that must not carry a body. Building a Response with one throws.
const NULL_BODY_STATUSES = new Set([204, 205, 304])

// The only API calls the dashboard makes (see src/lib/api.ts).
// Keys are normalised paths under /api; values are the allowed methods.
// The upstream URL is built from the key, never from the raw request path.
const ROUTES = new Map<string, readonly string[]>([
  ["logs/recent", ["GET", "HEAD"]],
  ["search", ["GET", "HEAD"]],
  ["stats", ["GET", "HEAD"]],
  ["anomalies", ["GET", "HEAD"]],
  ["services", ["GET", "HEAD"]],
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

// Warnings that should appear once per process, not on every request.
const warned = new Set<string>()
function warnOnce(id: string, message: string): void {
  if (warned.has(id)) return
  warned.add(id)
  console.warn(`[api proxy] ${message}`)
}

class ResponseTooLarge extends Error {}

function upstreamBase(): string {
  const raw = process.env.API_INTERNAL_URL?.trim() || DEFAULT_API_INTERNAL_URL
  return raw.replace(/\/+$/, "")
}

function timeoutMs(): number {
  const parsed = Number(process.env.API_PROXY_TIMEOUT_MS)
  if (!Number.isFinite(parsed) || parsed <= 0) return DEFAULT_TIMEOUT_MS
  if (parsed > MAX_TIMEOUT_MS) {
    warnOnce(
      "timeout-clamped",
      `API_PROXY_TIMEOUT_MS=${parsed} is above the maximum of ${MAX_TIMEOUT_MS}; using ${MAX_TIMEOUT_MS}.`
    )
    return MAX_TIMEOUT_MS
  }
  return parsed
}

function allowedHosts(): string[] {
  return (process.env.DASHBOARD_ALLOWED_HOSTS ?? "")
    .split(",")
    .map((entry) => entry.trim().toLowerCase())
    .filter(Boolean)
}

/** Split "host:port" or "[v6]:port" into its host name and full form. */
function parseHost(raw: string): { name: string; full: string } {
  const full = raw.trim().toLowerCase()
  const match = full.match(/^(\[[^\]]*\]|[^:]*)(?::\d+)?$/)
  return { name: match ? match[1] : full, full }
}

/**
 * True when the Host header is acceptable. An entry with a port must match
 * host and port exactly; an entry without one matches any port.
 */
function hostAllowed(hostHeader: string | null): boolean {
  const list = allowedHosts()
  if (list.length === 0) {
    if (process.env.LOGAI_API_KEY) {
      warnOnce(
        "no-host-list",
        "LOGAI_API_KEY is set but DASHBOARD_ALLOWED_HOSTS is empty. Set it to the host names you open the dashboard with, to block DNS rebinding."
      )
    }
    return true
  }
  if (!hostHeader) return false
  const host = parseHost(hostHeader)
  return list.some((entry) => {
    const wanted = parseHost(entry)
    const hasPort = wanted.full !== wanted.name
    return hasPort ? wanted.full === host.full : wanted.name === host.name
  })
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

/** Read a body stream in full, or give up once it passes `limit` bytes. */
async function readLimited(
  stream: ReadableStream<Uint8Array> | null,
  limit: number
): Promise<ArrayBuffer | null> {
  if (!stream) return new ArrayBuffer(0)
  const reader = stream.getReader()
  const chunks: Uint8Array[] = []
  let total = 0
  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    total += value.byteLength
    if (total > limit) {
      await reader.cancel().catch(() => {})
      return null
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

function isJson(contentType: string | null): boolean {
  if (!contentType) return false
  const mediaType = contentType.split(";")[0].trim().toLowerCase()
  return mediaType === "application/json"
}

/** True for errors that mean the API was too slow, not unreachable. */
function isTimeoutError(err: unknown): boolean {
  const cause = (err as { cause?: { code?: string } })?.cause
  return (
    cause?.code === "UND_ERR_HEADERS_TIMEOUT" ||
    cause?.code === "UND_ERR_BODY_TIMEOUT" ||
    (err as { name?: string })?.name === "TimeoutError"
  )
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
  // Refuse calls made by other websites. Browsers send Sec-Fetch-Site only
  // in secure contexts (HTTPS and localhost); "none" means the user typed the
  // URL. On plain http://ip:3001, and from curl or old browsers, it is
  // missing and allowed; chat then stays protected by the JSON Content-Type
  // check below, which a cross-site page cannot send without a preflight.
  const fetchSite = request.headers.get("sec-fetch-site")
  if (fetchSite && fetchSite !== "same-origin" && fetchSite !== "none") {
    return jsonError(403, "Cross-site requests are not allowed")
  }

  // Block DNS rebinding: only answer to the host names we were told about.
  if (!hostAllowed(request.headers.get("host"))) {
    return jsonError(403, "Host not allowed")
  }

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
  // Logged on errors. The query string can hold search terms, so leave it out.
  const label = `${request.method} /api/${key}`

  // Forward only what the API needs. The key comes from the server env, so
  // a browser can never pick its own.
  const headers = new Headers({ Accept: "application/json" })
  const apiKey = process.env.LOGAI_API_KEY
  if (apiKey) headers.set("X-API-Key", apiKey)

  let body: ArrayBuffer | undefined
  if (request.method === "POST") {
    // Only real JSON. A form or a typeless body can be sent cross-site
    // without a preflight, so it must never be accepted.
    const contentType = request.headers.get("content-type")
    if (!isJson(contentType)) {
      return jsonError(415, "Content-Type must be application/json")
    }
    const declared = Number(request.headers.get("content-length"))
    const read =
      Number.isFinite(declared) && declared > MAX_REQUEST_BYTES
        ? null
        : await readLimited(request.body, MAX_REQUEST_BYTES)
    if (read === null) {
      return jsonError(
        413,
        `Request body is larger than ${MAX_REQUEST_BYTES / 1024} KB`
      )
    }
    body = read
    headers.set("Content-Type", contentType as string)
  }

  // One time limit covers the whole exchange: connecting, waiting for the
  // answer and reading its body. It also stops if the browser goes away.
  const timeout = new AbortController()
  const timer = setTimeout(() => timeout.abort(), timeoutMs())
  const signal = AbortSignal.any([request.signal, timeout.signal])

  try {
    const upstream = await fetch(target, {
      method: request.method,
      headers,
      body,
      redirect: "manual",
      cache: "no-store",
      signal,
    })
    // Every API answer is small JSON, so read it in full here, inside the
    // time limit, instead of streaming a body that could stall forever.
    let data: ArrayBuffer | null = null
    if (request.method === "HEAD" || NULL_BODY_STATUSES.has(upstream.status)) {
      await upstream.body?.cancel().catch(() => {})
    } else {
      data = await readLimited(upstream.body, MAX_RESPONSE_BYTES)
      if (data === null) throw new ResponseTooLarge()
    }
    return new Response(data, {
      status: upstream.status,
      statusText: upstream.statusText,
      headers: buildResponseHeaders(upstream.headers),
    })
  } catch (err) {
    if (err instanceof ResponseTooLarge) {
      console.error(`[api proxy] ${label} answer was over 10 MB`)
      return jsonError(502, "The Stratum API answer was too large")
    }
    if (timeout.signal.aborted || isTimeoutError(err)) {
      console.error(`[api proxy] ${label} timed out`)
      return jsonError(504, "The Stratum API took too long to respond")
    }
    if (request.signal.aborted) {
      // The browser disconnected. Nobody is waiting for this response.
      return new Response(null, { status: 499 })
    }
    const cause = (err as { cause?: { code?: string } })?.cause?.code
    console.error(
      `[api proxy] ${label} failed: ${cause ?? (err as Error)?.name ?? "error"}`
    )
    return jsonError(502, "The Stratum API is unreachable")
  } finally {
    clearTimeout(timer)
  }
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
