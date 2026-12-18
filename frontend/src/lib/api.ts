export const API_BASE = "/api/v1";
export const AUTH_CHANGED_EVENT = "pbx:auth-changed";

export type AuthChangedDetail = { authenticated: boolean };

export function notifyAuthChanged(authenticated: boolean) {
  if (typeof window === "undefined") return;
  try {
    window.dispatchEvent(new CustomEvent<AuthChangedDetail>(AUTH_CHANGED_EVENT, { detail: { authenticated } }));
  } catch { /* noop */ }
}

function clearStorageKeysWithPrefixes(storage: Storage, prefixes: string[]) {
  try {
    const keys: string[] = [];
    for (let i = 0; i < storage.length; i++) {
      const key = storage.key(i);
      if (key && prefixes.some((p) => key.startsWith(p))) keys.push(key);
    }
    keys.forEach((key) => storage.removeItem(key));
  } catch { /* noop */ }
}

/**
 * Clear every auth/user-scoped value from both web storages.
 * Theme and other non-user UI preferences are intentionally preserved.
 */
export function clearAuthStorage() {
  if (typeof window === "undefined") return;
  const exactKeys = ["token", "domain", "domain_id"];
  const prefixes = ["webphone:", "user:"];
  try {
    exactKeys.forEach((key) => localStorage.removeItem(key));
    clearStorageKeysWithPrefixes(localStorage, prefixes);
  } catch { /* noop */ }
  try {
    exactKeys.forEach((key) => sessionStorage.removeItem(key));
    clearStorageKeysWithPrefixes(sessionStorage, prefixes);
  } catch { /* noop */ }
}

export function authHeaders(): HeadersInit {
  try {
    const token = typeof window !== "undefined" ? localStorage.getItem("token") : null;
    return token ? { Authorization: `Bearer ${token}` } : {};
  } catch {
    return {};
  }
}

export class ApiError extends Error {
  status: number;
  body: string;
  constructor(status: number, body: string) {
    super(`${status} ${body}`);
    this.status = status;
    this.body = body;
  }
}

export async function apiFetch(path: string, opts: RequestInit = {}) {
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
    Accept: "application/vnd.pbx.v1+json",
    ...(authHeaders() as Record<string, string>),
    ...((opts.headers as Record<string, string>) || {}),
  };
  const res = await fetch(`${API_BASE}${path}`, { credentials: "include", ...opts, headers });
  if (res.status === 401) {
    try {
      clearAuthStorage();
      notifyAuthChanged(false);
    } catch { /* noop */ }
    if (
      typeof window !== "undefined" &&
      !window.location.pathname.startsWith("/login") &&
      !window.location.pathname.startsWith("/setup")
    ) {
      const next = encodeURIComponent(window.location.pathname + window.location.search);
      window.location.href = `/login?next=${next}`;
    }
    const txt = await res.text();
    throw new ApiError(res.status, txt);
  }
  if (!res.ok) {
    const txt = await res.text();
    throw new ApiError(res.status, txt);
  }
  // handle 204
  if (res.status === 204) return null;
  const ct = res.headers.get("content-type") || "";
  if (ct.includes("application/json")) return res.json();
  return res.text();
}

export async function login(username: string, password: string, domain: string) {
  // Canonical versioned endpoint only — /auth/* 307-redirects to /api/v1/auth/*
  // credentials:include so httpOnly `access_token` cookie is stored; token also
  // returned for Bearer compat (kept in localStorage by caller).
  const res = await fetch(`${API_BASE}/auth/login`, {
    method: "POST",
    credentials: "include",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ username, password, domain }),
  });
  if (!res.ok) throw new Error("login failed");
  return res.json();
}
