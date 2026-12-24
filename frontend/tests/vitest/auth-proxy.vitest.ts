import { afterEach, expect, test, vi } from "vitest";
import { ALL } from "../../src/pages/api/auth/[...route]";

afterEach(() => vi.unstubAllGlobals());

test("the auth proxy passes on CSRF tokens and redirects", async () => {
  const backend = vi.fn(
    async (_url: string, _init: RequestInit) =>
      new Response(null, { status: 302, headers: { location: "https://provider.example/login" } }),
  );
  vi.stubGlobal("fetch", backend);
  const request = new Request("http://localhost:4321/api/auth/oauth/google", {
    headers: { "X-CSRF-Token": "t", Accept: "text/html" },
  });
  const context = { request, params: { route: "oauth/google" } };
  const res = await ALL(context as unknown as Parameters<typeof ALL>[0]);

  const [url, init] = backend.mock.calls[0];
  expect(url).toMatch(/\/auth\/oauth\/google$/);
  expect(init.redirect).toBe("manual");
  const headers = new Headers(init.headers);
  expect([headers.get("x-csrf-token"), headers.get("accept")]).toEqual(["t", "text/html"]);
  expect(res.status).toBe(302);
  expect(res.headers.get("location")).toBe("https://provider.example/login");
});
