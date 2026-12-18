import { describe, it, expect, beforeEach } from "vitest";
import { API_BASE, clearAuthStorage, notifyAuthChanged, AUTH_CHANGED_EVENT } from "./api";

describe("api", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  it("has correct base", () => {
    expect(API_BASE).toBe("/api/v1");
  });

  it("clears auth and user-scoped storage while preserving theme", () => {
    localStorage.setItem("token", "t");
    localStorage.setItem("domain", "example.com");
    localStorage.setItem("domain_id", "d1");
    localStorage.setItem("theme", "dark");
    localStorage.setItem("webphone:cfg:d1:u1", "{}");
    localStorage.setItem("webphone:history:d1:u1", "[]");
    localStorage.setItem("webphone:favorites:d1:u1", "[]");
    sessionStorage.setItem("webphone:secret:d1:u1", "secret");
    clearAuthStorage();
    expect(localStorage.getItem("token")).toBeNull();
    expect(localStorage.getItem("domain")).toBeNull();
    expect(localStorage.getItem("domain_id")).toBeNull();
    expect(localStorage.getItem("webphone:cfg:d1:u1")).toBeNull();
    expect(localStorage.getItem("webphone:history:d1:u1")).toBeNull();
    expect(localStorage.getItem("webphone:favorites:d1:u1")).toBeNull();
    expect(sessionStorage.getItem("webphone:secret:d1:u1")).toBeNull();
    expect(localStorage.getItem("theme")).toBe("dark");
  });

  it("dispatches auth changed events", () => {
    const listener = (e: Event) => {
      (globalThis as any).__authDetail = (e as CustomEvent).detail;
    };
    window.addEventListener(AUTH_CHANGED_EVENT, listener);
    notifyAuthChanged(false);
    window.removeEventListener(AUTH_CHANGED_EVENT, listener);
    expect((globalThis as any).__authDetail).toEqual({ authenticated: false });
    delete (globalThis as any).__authDetail;
  });
});
