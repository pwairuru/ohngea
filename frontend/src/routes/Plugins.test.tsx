import "@testing-library/jest-dom/vitest";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, waitFor, fireEvent } from "@testing-library/react";

const { apiFetchMock } = vi.hoisted(() => ({ apiFetchMock: vi.fn() }));

vi.mock("../lib/api", () => ({
  apiFetch: apiFetchMock,
}));

import { Plugins } from "./Plugins";
import { Toaster } from "../lib/toast";

describe("Plugins", () => {
  beforeEach(() => {
    apiFetchMock.mockReset();
  });

  it("shows honest error and toast instead of fake fallback plugins", async () => {
    apiFetchMock.mockImplementation((path: string) => {
      if (path === "/plugins") return Promise.reject(new Error("503 unavailable"));
      if (path === "/domains") return Promise.resolve({ data: [] });
      return Promise.resolve({ data: [] });
    });
    render(<><Plugins /><Toaster /></>);
    await waitFor(() => expect(screen.getByTestId("plugins-error")).toHaveTextContent(/503 unavailable/i));
    expect(screen.queryByText(/Queue wallboard/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/call_center/i)).not.toBeInTheDocument();
    expect(screen.getByTestId("toast")).toHaveTextContent(/503 unavailable/i);
  });

  it("encodes plugin and domain names in API URLs and opens Try API in a new tab", async () => {
    apiFetchMock.mockImplementation((path: string) => {
      if (path === "/plugins") {
        return Promise.resolve({ data: [{ name: "foo/bar?x=1", license: "MIT", description: "test plugin", category: "advanced" }] });
      }
      if (path === "/domains") return Promise.resolve({ data: [{ domain_id: "d/1", domain_name: "Domain" }] });
      if (path.startsWith("/domains/")) return Promise.resolve([]);
      return Promise.resolve({ data: [] });
    });
    const openSpy = vi.spyOn(window, "open").mockReturnValue(null);
    render(<Plugins />);
    const tryButton = await screen.findByText("Try API");
    fireEvent.click(tryButton);
    expect(openSpy).toHaveBeenCalledWith("/api/v1/foo%2Fbar%3Fx%3D1", "_blank", "noopener,noreferrer");
    await waitFor(() => expect(apiFetchMock).toHaveBeenCalledWith("/domains/d%2F1/plugins"));
    fireEvent.click(screen.getByText("Disable"));
    await waitFor(() => expect(apiFetchMock).toHaveBeenCalledWith(
      "/domains/d%2F1/plugins/foo%2Fbar%3Fx%3D1?enabled=false",
      { method: "PUT" }
    ));
    openSpy.mockRestore();
  });
});
