// What each redaction rule means, for the redaction summary. Only the sanitizer's own ids need a
// label: gitleaks and key rule ids (github-pat, slack-bot-token, ...) already name the provider and
// show as they are, and so does any id not listed here.

interface RuleLabel {
  label: string;
  hint: string;
}

const LABELS: Record<string, RuleLabel> = {
  "high-entropy-secret": {
    label: "Random-looking string",
    hint: "A long run of characters random enough to be a key or token.",
  },
  "known-value": {
    label: "Value from your .env, env vars, or MCP config",
    hint: "An exact match for a secret value found around the session.",
  },
  "secret-value": {
    label: "Value of a field named like a secret",
    hint: "The whole value of a field named like a secret. e.g. 'password' or 'api_key'.",
  },
  value: {
    label: "Secret found by its context",
    hint: "A value after PASSWORD=, an Authorization header, or a password in a URL.",
  },
  link: {
    label: "Link that grants access",
    hint: "An invite, reset, login or magic link.",
  },
  query: {
    label: "Secret in a URL query string",
    hint: "A token, key, code or signature parameter in a URL.",
  },
  cookie: {
    label: "Session cookie",
    hint: "A Cookie header or a session=… value.",
  },
  bearer: {
    label: "Bearer token",
    hint: "The token after Bearer in an Authorization header.",
  },
};

/** The label and hint to show for `rule`; an unlisted rule shows its id, with no hint. */
export function ruleLabel(rule: string): RuleLabel {
  return LABELS[rule] ?? { label: rule, hint: "" };
}
