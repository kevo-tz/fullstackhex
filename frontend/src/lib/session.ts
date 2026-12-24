import { getCsrfToken } from "./csrf";

/** Requests whose 401 is an answer about credentials, not an expired session. */
const NO_REFRESH = /^\/api\/auth\/(login|register|refresh|logout|forgot-password|reset-password)\b/;

/**
 * Wrap `fetch` for the API: identical concurrent GETs share one request, and a
 * 401 caused by an expired access token refreshes the session and tries again.
 *
 * All requests end when `pageSignal` aborts.
 */
export function createSessionFetch(origFetch: typeof fetch, pageSignal: AbortSignal): typeof fetch {
  const inFlightGet = new Map<string, Promise<Response>>();
  let refreshing: Promise<boolean> | null = null;

  function send(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
    const signal = init?.signal ? AbortSignal.any([init.signal, pageSignal]) : pageSignal;
    return origFetch(input, { ...init, signal });
  }

  async function dedupGet(url: string): Promise<Response> {
    let request = inFlightGet.get(url);
    if (!request) {
      request = send(url).finally(() => inFlightGet.delete(url));
      inFlightGet.set(url, request);
    }
    // A body can be read only once, so every caller gets its own copy.
    return (await request).clone();
  }

  /**
   * The access and refresh cookies are HttpOnly. The CSRF cookie is readable
   * and lives as long as the refresh token, so it tells whether there is one.
   */
  function hasSession(): boolean {
    return document.cookie.split("; ").some((c) => c.startsWith("csrf_token="));
  }

  async function refresh(staleToken: string): Promise<boolean> {
    // A refresh token works once. If another tab was first, use its result.
    if (getCsrfToken() !== staleToken) return hasSession();
    try {
      const res = await send("/api/auth/refresh", {
        method: "POST",
        headers: { "X-CSRF-Token": staleToken },
      });
      if (res.ok) {
        const data = await res.json().catch(() => ({}));
        if (data.csrf_token) sessionStorage.setItem("csrf_token", data.csrf_token);
        return true;
      }
      if (res.status === 401) {
        // The session is over: don't try again on every request.
        sessionStorage.removeItem("csrf_token");
        document.cookie = "csrf_token=; path=/; max-age=0";
      }
    } catch (err) {
      console.warn("Token refresh failed:", err instanceof Error ? err.message : String(err));
    }
    return false;
  }

  function refreshOnce(staleToken: string): Promise<boolean> {
    refreshing ??= (
      navigator.locks
        ? navigator.locks.request("session-refresh", () => refresh(staleToken))
        : refresh(staleToken)
    ).finally(() => {
      refreshing = null;
    });
    return refreshing;
  }

  return async (input, init) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    if (typeof input !== "string" || !url.startsWith("/api/")) return send(input, init);

    const attempt = () => (init === undefined ? dedupGet(url) : send(url, init));
    const token = getCsrfToken();
    const res = await attempt();
    if (res.status !== 401 || NO_REFRESH.test(url) || !hasSession()) return res;
    if (!(await refreshOnce(token))) return res;

    // The refresh replaced the CSRF token as well.
    const headers = new Headers(init?.headers);
    if (headers.has("X-CSRF-Token")) {
      headers.set("X-CSRF-Token", getCsrfToken());
      init = { ...init, headers };
    }
    return attempt();
  };
}
