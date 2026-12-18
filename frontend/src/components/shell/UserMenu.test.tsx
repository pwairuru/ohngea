import "@testing-library/jest-dom/vitest";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { MemoryRouter, Routes, Route } from "react-router-dom";

const { disconnectMock } = vi.hoisted(() => ({ disconnectMock: vi.fn(async () => {}) }));

vi.mock("../../context/WebPhoneContext", () => ({
  useWebPhone: () => ({ disconnect: disconnectMock }),
}));

vi.mock("../../lib/api", async () => {
  const actual = await vi.importActual("../../lib/api") as any;
  return {
    ...actual,
    apiFetch: vi.fn(() => Promise.resolve({ username: "admin", domain_id: "d1" })),
  };
});

import { UserMenu } from "./UserMenu";
import { toast, Toaster, clearToasts } from "../../lib/toast";

const fetchMock = vi.fn();

describe("UserMenu logout", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
    clearToasts();
    disconnectMock.mockClear();
    disconnectMock.mockResolvedValue(undefined);
    fetchMock.mockReset();
    fetchMock.mockResolvedValue({ ok: false, status: 401 } as any);
    vi.stubGlobal("fetch", fetchMock);
  });

  it("calls logout API, disconnects WebPhone, clears user storage/toasts, and navigates to login", async () => {
    const payload = { domain_id: "d1", sub: "u1" };
    const token = `h.${btoa(JSON.stringify(payload))}.s`;
    localStorage.setItem("token", token);
    localStorage.setItem("domain", "example.com");
    localStorage.setItem("domain_id", "d1");
    localStorage.setItem("theme", "dark");
    localStorage.setItem("webphone:cfg:d1:u1", JSON.stringify({ sip_uri: "sip:1001@example.com", wss_url: "wss://example.com/wss", auth_user: "1001" }));
    localStorage.setItem("webphone:history:d1:u1", "[]");
    localStorage.setItem("webphone:favorites:d1:u1", "[]");
    localStorage.setItem("webphone:devices:d1:u1", "{}");
    localStorage.setItem("webphone:dock:state", "shown");
    sessionStorage.setItem("webphone:secret:d1:u1", "s3cret");
    toast("saved");

    render(
      <MemoryRouter initialEntries={["/"]}>
        <Toaster />
        <Routes>
          <Route path="/" element={<UserMenu />} />
          <Route path="/login" element={<div data-testid="login-page">Login</div>} />
        </Routes>
      </MemoryRouter>
    );

    expect(screen.getByTestId("toast")).toBeInTheDocument();
    fireEvent.click(screen.getByLabelText("Account menu"));
    fireEvent.click(screen.getByTestId("logout-btn"));

    await waitFor(() => expect(screen.getByTestId("login-page")).toBeInTheDocument());
    expect(disconnectMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/auth/logout",
      expect.objectContaining({
        method: "POST",
        credentials: "include",
        headers: expect.objectContaining({ Authorization: `Bearer ${token}` }),
      })
    );
    expect(localStorage.getItem("token")).toBeNull();
    expect(localStorage.getItem("domain")).toBeNull();
    expect(localStorage.getItem("domain_id")).toBeNull();
    expect(localStorage.getItem("webphone:cfg:d1:u1")).toBeNull();
    expect(localStorage.getItem("webphone:history:d1:u1")).toBeNull();
    expect(localStorage.getItem("webphone:favorites:d1:u1")).toBeNull();
    expect(localStorage.getItem("webphone:devices:d1:u1")).toBeNull();
    expect(localStorage.getItem("webphone:dock:state")).toBeNull();
    expect(sessionStorage.getItem("webphone:secret:d1:u1")).toBeNull();
    expect(localStorage.getItem("theme")).toBe("dark");
    expect(screen.queryByTestId("toast")).not.toBeInTheDocument();
  });
});
