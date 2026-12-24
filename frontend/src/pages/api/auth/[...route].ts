export const prerender = false;

import type { APIRoute } from "astro";

// Dev fallback; production uses VITE_RUST_BACKEND_URL env var
const BACKEND =
  import.meta.env.VITE_RUST_BACKEND_URL || "http://localhost:8001";

const FORWARDED_HEADERS = [
  "accept",
  "authorization",
  "content-type",
  "cookie",
  "x-csrf-token",
  "x-forwarded-for",
  "x-trace-id",
];

export const ALL: APIRoute = async ({ request, params }) => {
  const route = params.route || "";
  const url = `${BACKEND}/auth/${route}${new URL(request.url).search}`;

  const headers = new Headers();
  for (const name of FORWARDED_HEADERS) {
    const value = request.headers.get(name);
    if (value) headers.set(name, value);
  }

  const init: RequestInit = {
    method: request.method,
    headers,
    // OAuth redirects are for the browser, together with their cookies.
    redirect: "manual",
  };

  if (request.method !== "GET" && request.method !== "HEAD") {
    init.body = await request.text();
  }

  try {
    const backendRes = await fetch(url, init);

    // Forward all backend response headers (security headers, content-type,
    // set-cookie, caching, etc.) so the auth proxy is fully transparent.
    // Using Headers() constructor which normalizes header names.
    const responseHeaders = new Headers(backendRes.headers);
    // fetch() has already decoded the body, so these no longer describe it.
    responseHeaders.delete("content-encoding");
    responseHeaders.delete("content-length");

    return new Response(backendRes.body, {
      status: backendRes.status,
      statusText: backendRes.statusText,
      headers: responseHeaders,
    });
  } catch {
    return new Response(JSON.stringify({ error: "Backend unreachable" }), {
      status: 502,
      headers: { "Content-Type": "application/json" },
    });
  }
};
