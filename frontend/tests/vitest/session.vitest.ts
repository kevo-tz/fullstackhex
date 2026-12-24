import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { errorMessage } from "../../src/lib/api-error";
import { getCsrfToken } from "../../src/lib/csrf";
import { createSessionFetch } from "../../src/lib/session";

type Handler = (url: string, init?: RequestInit) => Response;

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status });
}

function setCsrfCookie(value: string) {
  document.cookie = `csrf_token=${value}; path=/`;
}

describe("session fetch", () => {
  let calls: { url: string; csrf: string | null }[];

  function client(handler: Handler): typeof fetch {
    const backend = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({ url: String(input), csrf: new Headers(init?.headers).get("X-CSRF-Token") });
      await Promise.resolve();
      return handler(String(input), init);
    });
    return createSessionFetch(backend as unknown as typeof fetch, new AbortController().signal);
  }

  /** A backend whose access token has expired until the session is refreshed. */
  function expiredSession(): Handler {
    let fresh = false;
    return (url, init) => {
      if (url === "/api/auth/refresh") {
        fresh = true;
        setCsrfCookie("new");
        return json({ csrf_token: "new" });
      }
      if (!fresh) return json({ error: { message: "expired" } }, 401);
      const csrf = new Headers(init?.headers).get("X-CSRF-Token");
      if (init?.method === "POST" && csrf !== "new") return json({}, 403);
      return json({ url });
    };
  }

  beforeEach(() => {
    calls = [];
    sessionStorage.clear();
    setCsrfCookie("old");
  });

  afterEach(() => {
    document.cookie = "csrf_token=; path=/; max-age=0";
  });

  test("callers that share a GET can all read the body", async () => {
    const fetch = client(() => json({ email: "a@example.com" }));
    const both = await Promise.all([fetch("/api/auth/me"), fetch("/api/auth/me")]);
    expect(calls).toHaveLength(1);
    for (const res of both) expect(await res.json()).toEqual({ email: "a@example.com" });
  });

  test("an expired access token is refreshed, also for /api/auth/me", async () => {
    const fetch = client(expiredSession());
    const res = await fetch("/api/auth/me");
    expect(res.status).toBe(200);
    expect(calls.map((c) => c.url)).toEqual(["/api/auth/me", "/api/auth/refresh", "/api/auth/me"]);
    expect(calls[1].csrf).toBe("old");
  });

  test("the repeated request carries the new CSRF token", async () => {
    const fetch = client(expiredSession());
    const res = await fetch("/api/notes", {
      method: "POST",
      headers: { "X-CSRF-Token": getCsrfToken() },
      body: "{}",
    });
    expect(res.status).toBe(200);
    expect(calls.at(-1)).toEqual({ url: "/api/notes", csrf: "new" });
  });

  test("requests that fail together refresh once", async () => {
    const fetch = client(expiredSession());
    const all = await Promise.all([fetch("/api/notes"), fetch("/api/auth/me"), fetch("/api/x")]);
    expect(all.map((r) => r.status)).toEqual([200, 200, 200]);
    expect(calls.filter((c) => c.url === "/api/auth/refresh")).toHaveLength(1);
  });

  test("a refresh by another tab is used instead of repeated", async () => {
    let first = true;
    const fetch = client((url) => {
      if (!first) return json({ url });
      first = false;
      setCsrfCookie("other-tab");
      return json({}, 401);
    });
    expect((await fetch("/api/notes")).status).toBe(200);
    expect(calls.map((c) => c.url)).toEqual(["/api/notes", "/api/notes"]);
  });

  test("a wrong password is not answered with a refresh", async () => {
    const fetch = client(() => json({}, 401));
    expect((await fetch("/api/auth/login", { method: "POST" })).status).toBe(401);
    expect(calls).toHaveLength(1);
  });

  test("guests do not refresh, and a rejected refresh is not repeated", async () => {
    const fetch = client(() => json({}, 401));
    await fetch("/api/notes");
    expect(calls).toHaveLength(2);
    await fetch("/api/notes");
    expect(calls).toHaveLength(3);
  });

  test("a refresh that fails for another reason keeps the session", async () => {
    const fetch = client((url) => json({}, url === "/api/auth/refresh" ? 503 : 401));
    await fetch("/api/notes");
    expect(getCsrfToken()).toBe("old");
  });
});

test("the CSRF cookie wins over a stale sessionStorage copy", () => {
  sessionStorage.setItem("csrf_token", "stale");
  setCsrfCookie("current");
  expect(getCsrfToken()).toBe("current");
  document.cookie = "csrf_token=; path=/; max-age=0";
  expect(getCsrfToken()).toBe("stale");
});

test("errorMessage reads every error shape", async () => {
  const shapes: [unknown, string][] = [
    [{ error: { code: "UNAUTHORIZED", message: "Invalid credentials" } }, "Invalid credentials"],
    [{ error: "Something went wrong" }, "Something went wrong"],
    [{ error: null }, "Request failed (422)"],
    [{ error: {} }, "Request failed (422)"],
    [{}, "Request failed (422)"],
  ];
  for (const [body, message] of shapes) {
    expect(await errorMessage(json(body, 422))).toBe(message);
  }
  expect(await errorMessage(new Response("<html>", { status: 502 }), "Failed")).toBe("Failed");
});
