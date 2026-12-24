import type { HealthEntry } from "./health";

/** Show one service, the same way for polled and for live updates. */
export function showService(id: string, entry: HealthEntry): void {
  const { status = "unknown", error = "" } = entry;
  const ok = status === "ok";
  const hint = entry.fix || error;
  let dot = ok || status === "error" ? status : "degraded";
  let label = status;
  let detail = typeof entry.detail === "string" ? entry.detail : "";

  if (id === "rust" && !ok) {
    dot = "error";
  } else if (id === "python") {
    if (status === "unavailable") label = "not running";
    detail = entry.detail && !detail ? JSON.stringify(entry.detail, null, 2) : detail || error;
  } else if (id === "auth") {
    dot = ok ? "ok" : "degraded";
    label = ok ? "enabled" : "disabled";
    if (!ok) detail = entry.fix || "JWT_SECRET not set — auth disabled";
  } else if (error) {
    label = `error: ${error}`;
  }

  setStatus(id, dot, label);
  setDetail(id, ok ? "" : detail);
  setDiagnostic(id, ok ? "" : hint);
}

export function setStatus(id: string, status: string, label: string): void {
  const dot = document.getElementById("dot-" + id);
  const text = document.getElementById("text-" + id);
  if (dot) dot.className = "dot " + (status || "loading");
  if (text) {
    text.textContent = label || status || "…";
    const sr = document.getElementById("sr-" + id);
    if (sr) sr.textContent = id + ": " + (label || status || "…");
  }
}

export function setDetail(id: string, text: string): void {
  const el = document.getElementById("detail-" + id);
  if (el) el.textContent = text || "";
}

export function setDiagnostic(id: string, text: string): void {
  const el = document.getElementById("diag-" + id);
  if (!el) return;
  if (text) {
    el.textContent = text;
    el.classList.add("visible");
  } else {
    el.textContent = "";
    el.classList.remove("visible");
  }
}

export function showOutage(visible: boolean): void {
  const el = document.getElementById("outage-block");
  if (el) el.classList.toggle("visible", visible);
}
