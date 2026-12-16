// How many redactions the sanitizer made in the transcript on screen, by rule, most first, as the
// review server counts them over the whole upload (countRedactionsByRule in session-data).
import { ruleLabel } from "./redaction-labels";

export function RedactionSummary({ redactions }: { redactions: Record<string, number> }) {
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
    <div className="flex flex-wrap items-center gap-2 text-sm">
      <span className="font-medium text-foreground">
        {total.toLocaleString()} redaction{total === 1 ? "" : "s"} in this upload
      </span>
      {rules.map(([rule, count]) => {
        const { label, hint } = ruleLabel(rule);
        return (
          <span
            key={rule}
            title={hint ? `${hint} (${rule})` : rule}
            className="rounded-full border border-border bg-muted px-2 py-0.5 text-xs text-foreground"
          >
            {label} · {count.toLocaleString()}
          </span>
        );
      })}
      <span className="text-xs text-muted-foreground">Includes the request context.</span>
    </div>
  );
}
