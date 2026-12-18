import "@testing-library/jest-dom/vitest";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { Setup } from "./Setup";

describe("Setup", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve({
      ok: true,
      json: async () => ({ needs_setup: true }),
    })));
  });

  it("has no default admin password and enforces minLength 12", async () => {
    render(<MemoryRouter><Setup /></MemoryRouter>);
    expect(await screen.findByText("Initial Setup")).toBeInTheDocument();
    const password = screen.getByPlaceholderText("min 12 characters") as HTMLInputElement;
    expect(password).toHaveValue("");
    expect(password).toHaveAttribute("minlength", "12");
    expect(password).toBeRequired();
    expect(screen.getByDisplayValue("admin")).toBeInTheDocument();
  });
});
