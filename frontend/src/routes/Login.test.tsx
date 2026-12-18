import "@testing-library/jest-dom/vitest";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { Login } from "./Login";

describe("Login", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({
      ok: true,
      json: async () => ({ needs_setup: false }),
    })));
  });

  it("does not prefill default credentials and keeps login testids", async () => {
    render(<MemoryRouter><Login /></MemoryRouter>);
    expect(await screen.findByText("Sign in to Ohngea PBX")).toBeInTheDocument();
    await waitFor(() => expect(screen.getByTestId("login-domain")).toHaveValue(""));
    expect(screen.getByTestId("login-username")).toHaveValue("");
    expect(screen.getByTestId("login-password")).toHaveValue("");
  });
});
