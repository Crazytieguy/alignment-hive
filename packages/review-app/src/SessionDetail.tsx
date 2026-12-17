// The upload preview of one session or one of its agents, sanitized as it would upload: transcript,
// request records, the agent and workflow-run sidebar, and Upload and Exclude.
import { useCallback, useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { trpc } from "./trpc";
import { RedactionSummary } from "./RedactionSummary";
import { highlightRedactions } from "./redaction-highlight";
import { Alert, SessionViewer, Button, formatSessionId } from "@alignment-hive/ui";
import {
  countRedactionsByRule,
  isRequestType,
  readTranscript,
  toRecord,
  // Shared status rules — the exclusion veto is privacy-critical and must match the CLI exactly.
  canExclude,
  canUpload,
  type Entry,
} from "@alignment-hive/session-data";
import {
  StatusBadge,
  agentContentKey,
  contentKey,
  shortId,
  useExclude,
  useInFlight,
  useUpload,
  workflowRunKey,
  type ContentResult,
} from "./sessions";

/**
 * The upload records the review server sends: the transcript as the web viewer will parse it, and
 * the request records the upload carries whole, which the transcript shows none of.
 */
function parseUpload(uploadRecords: Array<unknown>) {
  const records = uploadRecords.flatMap((r) => toRecord(r) ?? []);
  const requests = records.filter((r) => isRequestType(r.type)).map((r) => r.data);
  return { entries: readTranscript(records).entries, requests };
}

/** Per-rule totals over `counts`, most first, as countRedactionsByRule sorts them. */
function sumByRule(counts: Array<Map<string, number>>): Record<string, number> {
  const total = new Map<string, number>();
  for (const m of counts) for (const [rule, n] of m) total.set(rule, (total.get(rule) ?? 0) + n);
  return Object.fromEntries([...total].sort(([a, x], [b, y]) => y - x || a.localeCompare(b)));
}

/** A blob's message role (a blob has no timestamp). */
function messageRole(r: Record<string, unknown>): string {
  const message = r.message;
  return message !== null && typeof message === "object" && "role" in message ? String(message.role) : "";
}

/** One request record, rendered as JSON only once opened: some run to tens of kilobytes. */
/**
 * "N redacted" for a row or request record with redaction counts `counts`: with a rule filter on,
 * that rule's markers, the total on hover; otherwise the total. Nothing when the count is 0.
 */
function RedactionBadge({ counts, rule }: { counts?: Map<string, number>; rule?: string }) {
  const total = counts ? [...counts.values()].reduce((a, b) => a + b, 0) : 0;
  const n = rule ? (counts?.get(rule) ?? 0) : total;
  if (n === 0) return null;
  return (
    <span title={rule ? `${total} redacted here in all` : undefined} className="font-mono text-xs text-muted-foreground">
      {n} redacted
    </span>
  );
}

function RequestRecord({
  record,
  counts,
  rule,
}: {
  record: Record<string, unknown>;
  counts: Map<string, number>;
  rule?: string;
}) {
  const [open, setOpen] = useState(false);
  return (
    <details onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary className="cursor-pointer font-mono text-xs text-muted-foreground hover:text-foreground">
        {String(record.type)} {typeof record.timestamp === "string" ? record.timestamp : messageRole(record)}
        <span className="float-right pr-1">
          <RedactionBadge counts={counts} rule={rule} />
        </span>
      </summary>
      {open && (
        <pre className="mt-1 max-h-96 overflow-auto whitespace-pre-wrap break-all rounded bg-muted p-2 text-[10px] leading-snug">
          {highlightRedactions(JSON.stringify(record, null, 2), rule)}
        </pre>
      )}
    </details>
  );
}

/** The request records shown, each with its own redaction counts (`counts[i]` is `records[i]`'s). */
function RequestRecords({
  records,
  counts,
  rule,
}: {
  records: Array<Record<string, unknown>>;
  counts: Array<Map<string, number>>;
  rule?: string;
}) {
  const kb = useMemo(() => Math.round(records.reduce((n, r) => n + JSON.stringify(r).length, 0) / 1024), [records]);
  if (records.length === 0) return null;
  return (
    // Open with a rule filter on, so its records' badges show; the records themselves stay closed.
    <details open={rule !== undefined} className="mt-4 min-w-0 rounded-lg border border-border bg-card p-4">
      <summary className="cursor-pointer text-sm font-medium text-foreground">
        Request context to upload ({records.length} records, {kb.toLocaleString()} KB)
      </summary>
      <p className="mt-2 text-xs text-muted-foreground">
        What Claude Code sent with each API request: the system prompt, tool definitions, instruction and memory
        files, injected context and request parameters.
      </p>
      <div className="mt-2 space-y-1">
        {records.map((r, i) => (
          <RequestRecord key={i} record={r} counts={counts[i]} rule={rule} />
        ))}
      </div>
    </details>
  );
}

/** Tool entries may carry the agent id with or without the agent- prefix. */
const bareAgentId = (agentId: string) => agentId.replace(/^agent-/, "");

// Sanitizing a large session takes a while, so a reopened preview shows from the cache at once,
// but it is refetched on every open, since Upload sends the file as it is then (the server's read
// cache keeps an unchanged file cheap).
const CONTENT_QUERY = { staleTime: 10 * 60_000, refetchOnMount: "always" } as const;

type Agent = ContentResult["agents"][number];
type WorkflowRun = ContentResult["workflowRuns"][number];

interface SessionDetailProps {
  sessionId: string;
  viewingAgentId?: string;
  onBack: () => void;
  onSelectAgent: (agentId: string) => void;
}

function AgentButton({
  agent,
  viewingAgentId,
  onSelect,
}: {
  agent: Agent;
  viewingAgentId?: string;
  onSelect: (agentId: string) => void;
}) {
  return (
    <button
      onClick={() => onSelect(agent.agentId)}
      aria-current={agent.agentId === viewingAgentId ? "page" : undefined}
      className={`font-mono text-sm hover:underline ${
        agent.agentId === viewingAgentId ? "text-foreground font-medium" : "text-primary"
      }`}
    >
      {formatSessionId(agent.sessionId)}
      {agent.agentType ? (
        <span className="ml-2 font-sans text-xs text-muted-foreground">{agent.agentType}</span>
      ) : null}
    </button>
  );
}

/** A run's full upload blob, fetched only once the user opens it. */
function RunBlob({ sessionId, runId }: { sessionId: string; runId: string }) {
  const [open, setOpen] = useState(false);
  const { data, error, isLoading } = useQuery({
    queryKey: workflowRunKey(sessionId, runId),
    queryFn: ({ signal }) => trpc.sessions.workflowRun.query({ sessionId, runId }, { signal }),
    enabled: open,
    ...CONTENT_QUERY,
  });
  return (
    <details className="mt-1" onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary className="cursor-pointer text-xs text-muted-foreground hover:text-foreground">
        Run metadata to upload (script, result, stats)
      </summary>
      {open && (
        <pre className="mt-1 max-h-64 overflow-auto rounded bg-muted p-2 text-[10px] leading-snug">
          {isLoading
            ? "Loading..."
            : error
              ? error instanceof Error ? error.message : "Failed to load run"
              : JSON.stringify(data?.blob, null, 2)}
        </pre>
      )}
    </details>
  );
}

function AgentSidebar({
  sessionId,
  agents,
  runs,
  viewingAgentId,
  onSelectAgent,
}: {
  sessionId: string;
  agents: Array<Agent>;
  runs: Array<WorkflowRun>;
  viewingAgentId?: string;
  onSelectAgent: (agentId: string) => void;
}) {
  // Group agents by workflowRunId; undefined => Task / non-workflow agents.
  const byRun = new Map<string | undefined, Array<Agent>>();
  for (const a of agents) {
    const list = byRun.get(a.workflowRunId) ?? [];
    list.push(a);
    byRun.set(a.workflowRunId, list);
  }
  const taskAgents = byRun.get(undefined) ?? [];
  // Union of run ids from agents AND run metadata, sorted for a stable order — so the
  // header count matches the rendered cards (the two sources are discovered independently).
  const runIds = [
    ...new Set<string>([
      ...[...byRun.keys()].filter((k): k is string => k !== undefined),
      ...runs.map((r) => r.workflowRunId),
    ]),
  ].sort();

  return (
    <div className="space-y-4 rounded-lg border border-border bg-card p-4">
      <h2 className="text-sm font-medium text-foreground">
        Agent Sessions ({agents.length}
        {runIds.length > 0 ? ` · ${runIds.length} workflow run${runIds.length === 1 ? "" : "s"}` : ""})
      </h2>

      {runIds.map((runId) => {
        const meta = runs.find((r) => r.workflowRunId === runId);
        const runAgents = byRun.get(runId) ?? [];
        const stats = [
          meta?.status,
          meta?.agentCount != null ? `${meta.agentCount} agents` : null,
          meta?.totalTokens != null ? `${meta.totalTokens.toLocaleString()} tok` : null,
        ].filter(Boolean);
        return (
          <div key={runId} className="rounded border border-border/60 p-2">
            <div className="text-xs font-medium text-foreground">
              {meta?.workflowName ?? "Workflow"} · {runId}
            </div>
            {stats.length > 0 && <div className="text-xs text-muted-foreground">{stats.join(" · ")}</div>}
            {meta && <RunBlob sessionId={sessionId} runId={meta.runId} />}
            {runAgents.length > 0 && (
              <ul className="mt-1 space-y-1">
                {runAgents.map((agent) => (
                  <li key={agent.sessionId}>
                    <AgentButton agent={agent} viewingAgentId={viewingAgentId} onSelect={onSelectAgent} />
                  </li>
                ))}
              </ul>
            )}
          </div>
        );
      })}

      {taskAgents.length > 0 && (
        <ul className="space-y-1">
          {taskAgents.map((agent) => (
            <li key={agent.sessionId}>
              <AgentButton agent={agent} viewingAgentId={viewingAgentId} onSelect={onSelectAgent} />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

export function SessionDetail({ sessionId, viewingAgentId, onBack, onSelectAgent }: SessionDetailProps) {
  const { data, isLoading, error } = useQuery({
    queryKey: contentKey(sessionId),
    queryFn: ({ signal }) => trpc.sessions.content.query({ sessionId }, { signal }),
    ...CONTENT_QUERY,
  });

  const viewingAgent = viewingAgentId ? data?.agents.find((a) => a.agentId === viewingAgentId) : undefined;

  const agentQuery = useQuery({
    queryKey: agentContentKey(sessionId, viewingAgentId),
    queryFn: ({ signal }) => trpc.sessions.agentContent.query({ sessionId, agentId: viewingAgentId! }, { signal }),
    enabled: !!viewingAgent,
    ...CONTENT_QUERY,
  });

  const excludeMutation = useExclude();
  const uploadMutation = useUpload();
  const excluding = useInFlight("exclude").has(sessionId);
  const uploading = useInFlight("upload").has(sessionId);

  const rawEntries = viewingAgentId ? agentQuery.data?.entries : data?.entries;
  const parsed = useMemo(() => (rawEntries ? parseUpload(rawEntries) : undefined), [rawEntries]);
  const displayId = viewingAgent ? viewingAgent.sessionId : sessionId;

  // Each entry's and request record's own redaction counts, for the row badges and the rule filter.
  const redactionsIn = useMemo(
    () =>
      parsed && {
        entries: new Map(parsed.entries.map((e) => [e.n, countRedactionsByRule([e])])),
        requests: parsed.requests.map((r) => countRedactionsByRule([r])),
      },
    [parsed],
  );
  // The chips count what the preview shows: the upload also carries copies the transcript view leaves out.
  const redactions = useMemo(
    () => redactionsIn && sumByRule([...redactionsIn.entries.values(), ...redactionsIn.requests]),
    [redactionsIn],
  );
  // The server counts the whole upload, which also carries copies the transcript view leaves out
  // (the same response, so the same content): what it counts beyond the preview, by rule.
  const uploadRedactions = viewingAgentId ? agentQuery.data?.redactions : data?.redactions;
  const notShown = useMemo(() => {
    if (!uploadRedactions || !redactions) return {};
    const extra = Object.entries(uploadRedactions).flatMap(([r, n]): Array<[string, number]> => {
      const more = n - (redactions[r] ?? 0);
      return more > 0 ? [[r, more]] : [];
    });
    return Object.fromEntries(extra.sort(([a, x], [b, y]) => y - x || a.localeCompare(b)));
  }, [uploadRedactions, redactions]);
  // The rule filter belongs to the transcript it was picked on: opening another one clears it.
  const [ruleFilter, setRuleFilter] = useState<{ displayId: string; rule: string }>();
  const rule = ruleFilter?.displayId === displayId ? ruleFilter.rule : undefined;
  const { entries, requests, requestCounts } = useMemo(() => {
    if (!parsed || !redactionsIn) return {};
    if (!rule) return { entries: parsed.entries, requests: parsed.requests, requestCounts: redactionsIn.requests };
    const kept = parsed.requests.flatMap((_, i) => (redactionsIn.requests[i].has(rule) ? [i] : []));
    return {
      entries: parsed.entries.filter((e) => redactionsIn.entries.get(e.n)?.has(rule)),
      requests: kept.map((i) => parsed.requests[i]),
      requestCounts: kept.map((i) => redactionsIn.requests[i]),
    };
  }, [rule, parsed, redactionsIn]);
  // With a rule filter on: how many of its markers are in the entries and request records shown.
  const matches = useMemo(() => {
    if (!rule || !redactionsIn || !entries || !requests) return undefined;
    const sum = (counts: Array<Map<string, number> | undefined>) => counts.reduce((n, m) => n + (m?.get(rule) ?? 0), 0);
    return {
      entries: entries.length,
      entryMarkers: sum(entries.map((e) => redactionsIn.entries.get(e.n))),
      requests: requests.length,
      requestMarkers: sum(redactionsIn.requests),
    };
  }, [rule, redactionsIn, entries, requests]);
  const renderText = useCallback((text: string) => highlightRedactions(text, rule), [rule]);
  const rowBadge = (entry: Entry) => <RedactionBadge counts={redactionsIn?.entries.get(entry.n)} rule={rule} />;

  if (isLoading) {
    return (
      <div className="flex h-96 items-center justify-center text-muted-foreground">
        Loading and sanitizing session...
      </div>
    );
  }

  if (error || !data) {
    return (
      <div className="flex h-96 items-center justify-center text-destructive">
        {error instanceof Error ? error.message : "Failed to load session"}
      </div>
    );
  }

  if (viewingAgentId && !viewingAgent) {
    return (
      <div className="flex h-96 items-center justify-center text-destructive">
        Agent session {formatSessionId(viewingAgentId)} not found in parent data
      </div>
    );
  }

  const agentsById = new Map(data.agents.map((a) => [a.agentId, a]));
  const renderAgentLink = (agentId: string) => {
    const agent = agentsById.get(bareAgentId(agentId));
    if (!agent) return <span className="font-mono text-xs text-muted-foreground">{formatSessionId(agentId)}</span>;
    return (
      <button onClick={() => onSelectAgent(agent.agentId)} className="font-mono text-xs text-primary hover:underline">
        {formatSessionId(agent.sessionId)}
      </button>
    );
  };

  const hasSidebar = data.agents.length > 0 || data.workflowRuns.length > 0 || viewingAgent;
  const id = shortId(sessionId);

  return (
    <div className="space-y-4">
      <div className="flex items-center gap-4">
        <span className="font-mono text-sm text-muted-foreground">
          {formatSessionId(displayId)}
        </span>
        {!viewingAgent && <StatusBadge {...data} />}
        {!viewingAgent && (
          <div className="ml-auto flex gap-2">
            {(uploading || canUpload(data.status)) && (
              <Button
                size="sm"
                variant="outline"
                onClick={() => uploadMutation.mutate(sessionId)}
                disabled={uploading || excluding}
                aria-label={`Upload session ${id} now`}
              >
                {uploading ? "Uploading…" : "Upload now"}
              </Button>
            )}
            {(excluding || canExclude(data.status, data.partialUpload)) && (
              <Button
                size="sm"
                variant="destructive"
                onClick={() => excludeMutation.mutate(sessionId, { onSuccess: () => onBack() })}
                disabled={excluding || uploading}
                title="Permanently exclude this session from upload"
                aria-label={`Exclude session ${id}`}
              >
                {excluding ? "Excluding…" : "Exclude"}
              </Button>
            )}
          </div>
        )}
      </div>
      <Alert variant="warning">
        This shows the sanitized version that would be uploaded. Verify that no secrets or sensitive data remain.
      </Alert>
      {redactions && (
        <RedactionSummary
          redactions={redactions}
          notShown={notShown}
          selected={rule}
          onSelect={(r) => setRuleFilter(r ? { displayId, rule: r } : undefined)}
          matches={matches}
        />
      )}

      <div className={`grid gap-4 ${hasSidebar ? "lg:grid-cols-[1fr_300px]" : ""}`}>
        <div>
          {entries ? (
            // Keyed so switching agents starts collapsed at the top instead of keeping the last one's rows open.
            <>
              <SessionViewer
                key={`${displayId}-${rule ?? ""}`}
                entries={entries}
                renderAgentLink={renderAgentLink}
                rowBadge={rowBadge}
                renderText={renderText}
              />
              <RequestRecords key={`requests-${displayId}-${rule ?? ""}`} records={requests!} counts={requestCounts!} rule={rule} />
            </>
          ) : agentQuery.error ? (
            <div className="flex h-96 items-center justify-center text-destructive">
              {agentQuery.error instanceof Error ? agentQuery.error.message : "Failed to load agent session"}
            </div>
          ) : (
            <div className="flex h-96 items-center justify-center text-muted-foreground">
              Loading and sanitizing agent session...
            </div>
          )}
        </div>

        {hasSidebar && (
          <div className="space-y-4">
            {viewingAgent && (
              <div className="rounded-lg border border-border bg-card p-4">
                <h2 className="mb-3 text-sm font-medium text-foreground">
                  Parent Session
                </h2>
                <button
                  onClick={onBack}
                  className="font-mono text-sm text-primary hover:underline"
                >
                  {formatSessionId(sessionId)}
                </button>
              </div>
            )}

            {(data.agents.length > 0 || data.workflowRuns.length > 0) && (
              <AgentSidebar
                sessionId={sessionId}
                agents={data.agents}
                runs={data.workflowRuns}
                viewingAgentId={viewingAgentId}
                onSelectAgent={onSelectAgent}
              />
            )}
          </div>
        )}
      </div>
    </div>
  );
}
