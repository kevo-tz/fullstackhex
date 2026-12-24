/**
 * The message of a failed API response: `{ error: { code, message } }` from the
 * backend, or `{ error: "…" }` from the proxy and the sidecar.
 */
export async function errorMessage(res: Response, fallback?: string): Promise<string> {
  const data = (await res.json().catch(() => null)) as { error?: unknown } | null;
  const error = data?.error;
  const message =
    typeof error === "object" && error !== null ? (error as { message?: unknown }).message : error;
  return typeof message === "string" && message
    ? message
    : (fallback ?? `Request failed (${res.status})`);
}
