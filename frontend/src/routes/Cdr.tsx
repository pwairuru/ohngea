import * as React from "react";
import { apiFetch, API_BASE } from "../lib/api";
import { DataTable } from "../components/DataTable";
import type { Column } from "../components/types";
import { PageHeader } from "../components/shell/PageHeader";
import { Button } from "../components/ui/button";
import { Label } from "../components/ui/label";
import { Input } from "../components/ui/input";
import { Card, CardContent, CardHeader, CardTitle } from "../components/ui/card";
import { toast, toastError } from "../lib/toast";
import { formatDateTime, formatDuration } from "../lib/format";

const columns: Column<any>[] = [
  { key: "start_stamp", header: "Start", sortable: true, cell: (r) => formatDateTime(r.start_stamp) },
  { key: "caller_id_name", header: "Caller Name", sortable: true },
  { key: "caller_id_number", header: "Caller", sortable: true, className: "num" },
  { key: "destination_number", header: "Destination", sortable: true, className: "num" },
  { key: "direction", header: "Dir", sortable: true },
  { key: "duration", header: "Dur", sortable: true, className: "num", cell: (r) => formatDuration(r.duration ?? r.billsec) },
  { key: "billsec", header: "Billsec", sortable: true, className: "num", cell: (r) => formatDuration(r.billsec) },
  { key: "hangup_cause", header: "Hangup", sortable: true },
  { key: "status", header: "Status", sortable: true },
];

type CdrFilters = {
  extension: string;
  direction: string;
  status: string;
  hangup_cause: string;
  start_stamp_begin: string;
  start_stamp_end: string;
  recording: string;
};

const emptyFilters: CdrFilters = {
  extension: "",
  direction: "",
  status: "",
  hangup_cause: "",
  start_stamp_begin: "",
  start_stamp_end: "",
  recording: "",
};

function buildFilterParams(filters: CdrFilters, search?: string): URLSearchParams {
  const params = new URLSearchParams();
  const add = (key: string, value: string) => {
    const v = value.trim();
    if (v) params.set(key, v);
  };
  add("filter[extension]", filters.extension);
  add("direction", filters.direction);
  add("status", filters.status);
  add("hangup_cause", filters.hangup_cause);
  add("start_stamp_begin", filters.start_stamp_begin);
  add("start_stamp_end", filters.start_stamp_end);
  add("recording", filters.recording);
  if (search) add("q", search);
  return params;
}

function filenameFromDisposition(cd: string | null): string | null {
  if (!cd) return null;
  const m = /filename="?([^";]+)"?/i.exec(cd);
  if (!m) return null;
  const raw = m[1].trim();
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

export function Cdr() {
  const [summary, setSummary] = React.useState<Record<string, any> | null>(null);
  const [filters, setFilters] = React.useState<CdrFilters>(emptyFilters);
  const [appliedFilters, setAppliedFilters] = React.useState<CdrFilters>(emptyFilters);
  const [searchQuery, setSearchQuery] = React.useState("");
  const [reloadKey, setReloadKey] = React.useState(0);

  React.useEffect(() => {
    apiFetch("/analytics/summary")
      .then((r: any) => setSummary(r ?? null))
      .catch(() => setSummary(null));
  }, [reloadKey]);

  const setFilter = (key: keyof CdrFilters) => (e: React.ChangeEvent<HTMLInputElement>) =>
    setFilters((f) => ({ ...f, [key]: e.target.value }));

  const doExport = async () => {
    try {
      const params = buildFilterParams(appliedFilters, searchQuery);
      const qs = params.toString();
      const token = (() => { try { return localStorage.getItem("token"); } catch { return null; } })();
      const res = await fetch(`${API_BASE}/cdr/export${qs ? `?${qs}` : ""}`, {
        credentials: "include",
        headers: token ? { Authorization: `Bearer ${token}` } : {},
      });
      const ct = res.headers.get("content-type") || "";
      if (!res.ok || (!ct.includes("text/csv") && !ct.includes("text/plain") && !ct.includes("octet-stream"))) {
        const txt = await res.text();
        throw new Error(txt.slice(0, 300) || `export failed (${res.status})`);
      }
      const csv = await res.text();
      const blob = new Blob([csv], { type: "text/csv;charset=utf-8" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = filenameFromDisposition(res.headers.get("content-disposition")) || "cdr-export.csv";
      a.style.display = "none";
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      toast("CDR exported", { variant: "success" });
    } catch (err) { toastError(err); }
  };

  const appliedParams = buildFilterParams(appliedFilters);
  const resource = appliedParams.toString() ? `/cdr?${appliedParams.toString()}` : "/cdr";
  const onQueryChange = React.useCallback((value: string) => setSearchQuery(value), []);

  return (
    <>
      <PageHeader
        title="Call Detail Records"
        description="CDR history with analytics summary"
        actions={
          <>
            <Button variant="outline" onClick={doExport}>Export CSV</Button>
            <Button
              variant="outline"
              disabled
              title="CDRs are imported automatically by FreeSWITCH mod_xml_cdr; no manual spool queue is available"
            >
              Queue Import
            </Button>
          </>
        }
      />
      {summary && (
        <div className="grid grid-cols-2 md:grid-cols-4 gap-3">
          {Object.entries(summary).slice(0, 8).map(([k, v]) => (
            <Card key={k}>
              <CardHeader><CardTitle className="text-xs uppercase text-muted-foreground">{k.replace(/_/g, " ")}</CardTitle></CardHeader>
              <CardContent className="text-2xl font-bold num">{typeof v === "object" ? JSON.stringify(v).slice(0, 40) : String(v)}</CardContent>
            </Card>
          ))}
        </div>
      )}
      <Card>
        <CardContent className="grid gap-3 p-3 sm:grid-cols-2 lg:grid-cols-4">
          <div>
            <Label htmlFor="cdr-extension">Extension</Label>
            <Input id="cdr-extension" value={filters.extension} onChange={setFilter("extension")} placeholder="1001" />
          </div>
          <div>
            <Label htmlFor="cdr-direction">Direction</Label>
            <Input id="cdr-direction" value={filters.direction} onChange={setFilter("direction")} placeholder="inbound / outbound" />
          </div>
          <div>
            <Label htmlFor="cdr-status">Status</Label>
            <Input id="cdr-status" value={filters.status} onChange={setFilter("status")} placeholder="answered / missed" />
          </div>
          <div>
            <Label htmlFor="cdr-hangup">Hangup cause</Label>
            <Input id="cdr-hangup" value={filters.hangup_cause} onChange={setFilter("hangup_cause")} placeholder="NORMAL_CLEARING" />
          </div>
          <div>
            <Label htmlFor="cdr-start-begin">Start from</Label>
            <Input id="cdr-start-begin" type="date" value={filters.start_stamp_begin} onChange={setFilter("start_stamp_begin")} />
          </div>
          <div>
            <Label htmlFor="cdr-start-end">Start to</Label>
            <Input id="cdr-start-end" type="date" value={filters.start_stamp_end} onChange={setFilter("start_stamp_end")} />
          </div>
          <div>
            <Label htmlFor="cdr-recording">Recording</Label>
            <Input id="cdr-recording" value={filters.recording} onChange={setFilter("recording")} placeholder="true / false" />
          </div>
          <div className="flex items-end gap-2">
            <Button variant="outline" onClick={() => { setAppliedFilters({ ...filters }); setReloadKey((k) => k + 1); }}>Apply</Button>
            <Button variant="ghost" onClick={() => { setFilters(emptyFilters); setAppliedFilters(emptyFilters); setSearchQuery(""); setReloadKey((k) => k + 1); }}>Clear</Button>
          </div>
        </CardContent>
      </Card>
      <DataTable
        resource={resource}
        columns={columns}
        perPage={20}
        reloadKey={reloadKey}
        onQueryChange={onQueryChange}
        searchPlaceholder="Search CDR…"
        emptyTitle="No calls"
        emptyDescription="CDRs arrive via mod_xml_cdr"
      />
    </>
  );
}
