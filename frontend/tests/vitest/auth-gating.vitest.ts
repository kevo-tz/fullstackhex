import { describe, expect, test, beforeEach, vi } from "vitest";

function buildDashboardHTML(): string {
  return `<!DOCTYPE html>
<html><body>
<div id="dashboard-content" style="display:none">
  <span id="user-email"></span>
  <span id="user-name"></span>
  <span id="user-provider"></span>
  <button id="dashboard-logout">Log out</button>
</div>
<div class="guard-msg" id="auth-guard">
  <p>You need to be logged in</p>
  <a href="/login">Sign in</a>
</div>
</body></html>`;
}

async function fetchUser(): Promise<Record<string, string> | null> {
  try {
    const res = await fetch("/api/auth/me");
    if (!res.ok) return null;
    const data = await res.json();
    if (data?.status === "disabled") return null;
    return data;
  } catch {
    return null;
  }
}

async function renderDashboard(): Promise<void> {
  const content = document.getElementById("dashboard-content")!;
  const guard = document.getElementById("auth-guard")!;

  try {
    const user = await fetchUser();
    if (!user) {
      guard.style.display = "block";
      content.style.display = "none";
    } else {
      content.style.display = "block";
      guard.style.display = "none";
      document.getElementById("user-email")!.textContent = user.email || "\u2014";
      document.getElementById("user-name")!.textContent = user.name || "\u2014";
      document.getElementById("user-provider")!.textContent = user.provider || "email";
    }
  } catch {
    guard.style.display = "block";
    content.style.display = "none";
  }
}

describe("Dashboard auth gating", () => {
  beforeEach(() => {
    document.body.innerHTML = buildDashboardHTML();
  });

  test("shows auth guard when fetch responds with 401", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(null, { status: 401 })));
    await renderDashboard();
    expect(document.getElementById("dashboard-content")!.style.display).toBe("none");
    expect(document.getElementById("auth-guard")!.style.display).toBe("block");
    vi.unstubAllGlobals();
  });

  test("shows auth guard when fetch fails", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new Error("network error")));
    await renderDashboard();
    expect(document.getElementById("dashboard-content")!.style.display).toBe("none");
    expect(document.getElementById("auth-guard")!.style.display).toBe("block");
    vi.unstubAllGlobals();
  });

  test("shows auth guard when auth is disabled", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response(JSON.stringify({ status: "disabled" }), {
          status: 200,
          headers: { "content-type": "application/json" },
        }),
      ),
    );
    await renderDashboard();
    expect(document.getElementById("dashboard-content")!.style.display).toBe("none");
    expect(document.getElementById("auth-guard")!.style.display).toBe("block");
    vi.unstubAllGlobals();
  });

  test("shows dashboard content when authenticated", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response(
          JSON.stringify({
            user_id: "u1",
            email: "test@example.com",
            name: "Test",
            provider: "local",
          }),
          {
            status: 200,
            headers: { "content-type": "application/json" },
          },
        ),
      ),
    );
    await renderDashboard();
    expect(document.getElementById("dashboard-content")!.style.display).toBe("block");
    expect(document.getElementById("auth-guard")!.style.display).toBe("none");
    vi.unstubAllGlobals();
  });

  test("displays user info from fetch response", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response(
          JSON.stringify({
            user_id: "u2",
            email: "alice@example.com",
            name: "Alice",
            provider: "google",
          }),
          {
            status: 200,
            headers: { "content-type": "application/json" },
          },
        ),
      ),
    );
    await renderDashboard();
    expect(document.getElementById("user-email")!.textContent).toBe("alice@example.com");
    expect(document.getElementById("user-name")!.textContent).toBe("Alice");
    expect(document.getElementById("user-provider")!.textContent).toBe("google");
    vi.unstubAllGlobals();
  });

  test("falls back to dash on missing user fields", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(
        new Response(
          JSON.stringify({
            user_id: "u3",
            email: "bob@example.com",
            name: null,
            provider: "local",
          }),
          {
            status: 200,
            headers: { "content-type": "application/json" },
          },
        ),
      ),
    );
    await renderDashboard();
    expect(document.getElementById("user-name")!.textContent).toBe("\u2014");
    expect(document.getElementById("user-email")!.textContent).toBe("bob@example.com");
    vi.unstubAllGlobals();
  });
});
