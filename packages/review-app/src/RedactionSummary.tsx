// How many redactions the preview on screen shows, by rule, most first: its transcript entries and
// request records, counted with countRedactionsByRule (session-data). A rule's
// chip filters the preview to the entries and request records that hold it.
import { ruleLabel } from "./redaction-labels";

interface RedactionSummaryProps {
  redactions: Record<string, number>;
  /** The rule the preview is filtered to, if any. */
  selected?: string;
  onSelect: (rule: string | undefined) => void;
  /** With a rule selected: how many transcript entries and request records hold it, and its markers in each. */
  matches?: { entries: number; entryMarkers: number; requests: number; requestMarkers: number };
}

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;

export function RedactionSummary({ redactions, selected, onSelect, matches }: RedactionSummaryProps) {
  const rules = Object.entries(redactions);
  const total = rules.reduce((n, [, count]) => n + count, 0);

  if (total === 0) {
    return (
      <p className="text-sm text-muted-foreground">
        No redactions found. Check carefully for secrets the rules can't see, such as passwords that aren't random.
      </p>
    );
  }

  return (
    <div className="space-y-1">
      <div className="flex flex-wrap items-center gap-2 text-sm">
        <span className="font-medium text-foreground">{plural(total, "redaction")} shown</span>
        {rules.map(([rule, count]) => {
          const { label, hint } = ruleLabel(rule);
          const active = rule === selected;
          return (
            <button
              key={rule}
              type="button"
              onClick={() => onSelect(active ? undefined : rule)}
              aria-pressed={active}
              title={`${hint ? `${hint} (${rule})` : rule}. ${active ? "Click to show everything." : "Click to show only where it is."}`}
              className={`rounded-full border px-2 py-0.5 text-xs ${
                active
                  ? "border-primary bg-primary text-primary-foreground"
                  : "border-border bg-muted text-foreground hover:border-primary"
              }`}
            >
              {label} · {count.toLocaleString()}
            </button>
          );
        })}
        <span className="text-xs text-muted-foreground">Includes the request context.</span>
      </div>
      {selected && matches && (
        <p className="text-xs text-muted-foreground">
          Showing {ruleLabel(selected).label}: {matches.entryMarkers.toLocaleString()} in{" "}
          {plural(matches.entries, "entry", "entries")} and {matches.requestMarkers.toLocaleString()} in{" "}
          {plural(matches.requests, "request record")}.{" "}
          <button type="button" onClick={() => onSelect(undefined)} className="text-primary hover:underline">
            Show everything
          </button>
        </p>
      )}
    </div>
  );
}
