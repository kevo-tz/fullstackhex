import { test, expect } from "@playwright/test";
import { getSharedTestUser, registerTestUser } from "./auth-helpers";

test.describe("Auth Login", () => {
  let testUser: Awaited<ReturnType<typeof registerTestUser>>;

  test.beforeAll(async () => {
    testUser = getSharedTestUser() ?? await registerTestUser();
  });

  test("login form submits, redirects, and shows user info", async ({ page }) => {
      await page.goto("/login");

      // Fill form
      await page.fill('input[name="email"]', testUser.email);
      await page.fill('input[name="password"]', testUser.password);
      await page.click('button[type="submit"]');

      // Should redirect to profile
      await page.waitForURL("/profile", { timeout: 15000 });

      // Profile content should be visible (not auth guard)
      await expect(page.locator("#profile-content")).toBeVisible();

      // User info should match registered user
      await expect(page.locator("#user-email")).toHaveText(testUser.email);
      await expect(page.locator("#user-name")).toHaveText(testUser.name);
      await expect(page.locator("#user-provider")).toHaveText("local");
    });

  test.describe("invalid credentials", () => {
    test("shows error and stays on login page", async ({ browser }) => {
      // Fresh context — no session cookies
      const context = await browser.newContext();
      const page = await context.newPage();

      await page.goto("/login");
      await page.fill('input[name="email"]', "nonexistent@test.com");
      await page.fill('input[name="password"]', "wrong-password");
      await page.click('button[type="submit"]');

      // Error message should appear
      await expect(page.locator("#auth-error")).toHaveClass(/visible/);
      // Should still be on login page
      expect(page.url()).toContain("/login");

      await context.close();
    });
  });
});

test.describe("Session", () => {
  test("survives an expired access token and ends with logout", async ({ page, context }) => {
    const user = getSharedTestUser() ?? (await registerTestUser());
    await page.goto("/login");
    await page.fill("#email", user.email);
    await page.fill("#password", user.password);
    await page.click("#submit-btn");
    await page.waitForURL("**/profile");
    await expect(page.locator("#user-email")).toHaveText(user.email);

    // The short-lived cookies are gone; the refresh cookie is still there.
    await context.clearCookies({ name: /^(access_token|session)$/ });
    await page.reload();
    await expect(page.locator("#user-email")).toHaveText(user.email);
    await expect(page.locator("#auth-nav .user-menu")).toHaveText(user.email);

    await page.click("#nav-logout");
    await page.waitForURL("**/login");
    await page.goto("/profile");
    await expect(page.locator("#auth-guard")).toBeVisible();
    const left = (await context.cookies()).filter((c) => c.value !== "");
    expect(left.map((c) => c.name)).toEqual([]);
  });
});
