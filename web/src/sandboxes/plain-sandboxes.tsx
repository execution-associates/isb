// Plain sandboxes: the ones `isb create` and `isb up` make without --org, in
// incus' own `default` project. That project is no org (the default org is
// `isb-default`), so sandbox_list never sees them; a superadmin reads them from
// host_inventory. Read only: the org tools cannot reach outside their org.
import { useQuery } from "@tanstack/react-query";
import { Clock, HardDrive } from "lucide-react";
import { useMemo, useState } from "react";
import { Link } from "react-router";
import { callTool } from "@/api/tools";
import { QueryError } from "@/apps/components";
import { Empty, Panel } from "@/components/confirm";
import { StatusBadge } from "@/components/status";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";
import type { HostInstance, HostProject } from "@/pages/host";
import { RowsSkeleton, Tag } from "@/pages/org-ui";
import { expiresIn, expiringSoon, plainSandboxes, statusTone } from "./util";

export function PlainSandboxes() {
  const inv = useQuery({
    queryKey: ["tool", "host_inventory"],
    queryFn: () => callTool<{ projects: HostProject[]; instances: HostInstance[] }>("host_inventory"),
    refetchInterval: 15_000,
  });
  const [q, setQ] = useState("");
  const list = useMemo(() => plainSandboxes(inv.data?.instances ?? [], q), [inv.data, q]);
  const total = useMemo(() => plainSandboxes(inv.data?.instances ?? [], ""), [inv.data]);
  const running = total.filter((i) => i.status === "Running").length;
  return (
    <Panel
      icon={<HardDrive />}
      title="Plain sandboxes, in no org"
      count={inv.data ? (q ? list.length : total.length) : undefined}
      action={<Input value={q} onChange={(e) => setQ(e.target.value)} placeholder="Filter by name, label, image, address" className="h-8 w-full sm:w-72" aria-label="Filter plain sandboxes" />}
      description={
        <>
          Made on the host with <code className="font-mono text-xs">isb create</code> or <code className="font-mono text-xs">isb up</code> without <code className="font-mono text-xs">--org</code>, so
          they live in incus' own <code className="font-mono text-xs">default</code> project rather than this org's <code className="font-mono text-xs">isb-default</code>.
          {inv.data && ` ${running} of ${total.length} running.`} Shown to superadmins only; manage them with the isb CLI, or see every instance on the{" "}
          <Link to="/host" className="underline underline-offset-2">
            Host
          </Link>{" "}
          page.
        </>
      }
    >
      {inv.isLoading ? (
        <div className="p-5">
          <RowsSkeleton />
        </div>
      ) : inv.error ? (
        <div className="p-5">
          <QueryError error={inv.error} />
        </div>
      ) : list.length === 0 ? (
        <Empty icon={<HardDrive />} title={q ? "Nothing matches" : "No plain sandboxes"} />
      ) : (
        <ul className="divide-y">
          {list.map((i) => {
            const labels = Object.entries(i.labels ?? {});
            return (
              <li key={i.name} className="grid gap-2 px-5 py-3 sm:grid-cols-[minmax(0,1.4fr)_minmax(0,1fr)_minmax(0,1fr)] sm:items-center sm:gap-4">
                <div className="min-w-0">
                  <div className="flex min-w-0 items-center gap-2">
                    <span className="truncate font-mono text-[13px] font-medium">{i.name}</span>
                    {i.type === "virtual-machine" && <Tag>VM</Tag>}
                    <StatusBadge tone={statusTone(i.status)}>{i.status}</StatusBadge>
                  </div>
                  <div className="mt-0.5 truncate text-xs text-muted-foreground" title={i.image ?? undefined}>
                    {i.image ?? "no image description"}
                  </div>
                </div>
                <div className="flex min-w-0 flex-wrap gap-1">
                  {labels.length === 0 ? (
                    <span className="text-xs text-muted-foreground">no labels</span>
                  ) : (
                    labels.map(([k, v]) => (
                      <Tag key={k} mono title={`user.${k}`}>
                        {k}={v}
                      </Tag>
                    ))
                  )}
                </div>
                <div className="min-w-0 text-xs text-muted-foreground">
                  <div className={cn("flex items-center gap-1.5", expiringSoon(i.expires_at) && "text-[color-mix(in_oklch,var(--warning)_75%,var(--foreground))]")}>
                    <Clock className="size-3.5 shrink-0" />
                    <span className="truncate">{i.expires_at ? `Expires ${expiresIn(i.expires_at)}` : "No expiry"}</span>
                  </div>
                  <div className="truncate font-mono text-[12px]">{i.addresses[0] ?? "no address"}</div>
                </div>
              </li>
            );
          })}
        </ul>
      )}
    </Panel>
  );
}
