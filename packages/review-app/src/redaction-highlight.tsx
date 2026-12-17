// Redaction markers marked out in the preview's text, so they stand out while scanning. With a rule
// filter on, that rule's markers are emphasized and the others faded.
import type { ReactNode } from "react";
import { splitRedactions } from "@alignment-hive/session-data";
import { ruleLabel } from "./redaction-labels";

/** `text` with each redaction marker in a <mark>; text with none comes back as it is. */
export function highlightRedactions(text: string, selected?: string): ReactNode {
  const parts = splitRedactions(text);
  if (!parts.some((p) => p.rule !== undefined)) return text;
  return parts.map((part, i) => {
    if (part.rule === undefined) return part.text;
    const { label, hint } = ruleLabel(part.rule);
    const tone =
      selected === undefined
        ? "bg-amber-200 text-amber-950 dark:bg-amber-500/30 dark:text-amber-100"
        : part.rule === selected
          ? "bg-amber-400 text-amber-950 ring-1 ring-amber-600 dark:bg-amber-400 dark:text-amber-950"
          : "bg-amber-100 text-amber-900/60 dark:bg-amber-500/10 dark:text-amber-100/50";
    return (
      <mark key={i} title={hint ? `${label}: ${hint}` : label} className={`rounded px-0.5 ${tone}`}>
        {part.text}
      </mark>
    );
  });
}
