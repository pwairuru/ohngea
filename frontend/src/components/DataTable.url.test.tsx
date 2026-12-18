import "@testing-library/jest-dom";
import * as React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { DataTable } from "./DataTable";
import { apiFetch } from "../lib/api";

vi.mock("../lib/api", () => ({ apiFetch: vi.fn() }));

const rows = [{ extension: "1001", name: "Alice" }];
const cols = [
  { key: "extension", header: "Extension", sortable: true },
  { key: "name", header: "Name" },
];

describe("DataTable URL construction", () => {
  beforeEach(() => {
    (apiFetch as ReturnType<typeof vi.fn>).mockReset();
    (apiFetch as ReturnType<typeof vi.fn>).mockResolvedValue({ data: rows, total: 1 });
  });

  it("merges paging params into an existing resource query without a second ?", async () => {
    render(
      <MemoryRouter>
        <DataTable resource="/cdr?filter[extension]=1001&direction=inbound" columns={cols} />
      </MemoryRouter>,
    );
    await screen.findAllByText("Alice");
    const calls = (apiFetch as ReturnType<typeof vi.fn>).mock.calls;
    const called = calls[calls.length - 1]?.[0] as string;
    expect(called).not.toContain("?filter[extension]=1001&direction=inbound?");
    expect(called.match(/\?/g)).toHaveLength(1);
    const [path, query] = called.split("?");
    expect(path).toBe("/cdr");
    const params = new URLSearchParams(query);
    expect(params.get("filter[extension]")).toBe("1001");
    expect(params.get("direction")).toBe("inbound");
    expect(params.get("page")).toBe("1");
    expect(params.get("per_page")).toBe("20");
  });

  it("keeps sort/order and q params on the same query string", async () => {
    render(
      <MemoryRouter>
        <DataTable resource="/cdr?filter[extension]=1001" columns={cols} />
      </MemoryRouter>,
    );
    await screen.findAllByText("Alice");
    const calls = (apiFetch as ReturnType<typeof vi.fn>).mock.calls;
    const params = new URLSearchParams(
      ((calls[calls.length - 1]?.[0] as string) || "").split("?")[1] || "",
    );
    expect(params.get("filter[extension]")).toBe("1001");
    await waitFor(() => expect(params.get("page")).toBe("1"));
  });
});
