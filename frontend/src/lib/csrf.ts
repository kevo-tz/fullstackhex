/**
 * The CSRF token to send as `X-CSRF-Token`. The backend compares it with the
 * cookie, so the cookie wins: the copy in sessionStorage goes stale when
 * another tab refreshes the session.
 */
export function getCsrfToken(): string {
  const cookie = document.cookie.split("; ").find((c) => c.startsWith("csrf_token="));
  return cookie?.slice("csrf_token=".length) || sessionStorage.getItem("csrf_token") || "";
}
