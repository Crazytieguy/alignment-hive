import type { EngineInterface } from 'claude-code'

import { hive } from './cli'

// The upload judge (experimental; off unless the person names a model in `uploadJudgeModel` and turned judging on for the
// project's upload policy, `hive upload policy`). This module is a courier: the CLI decides which session needs judging,
// what the model sees of it and what its answer is worth (packages/hive-cli src/commands/upload-judge.ts); this carries
// the finished prompt to the model and the raw reply back.

/** The models a judge may ask. There is no other to fall back on: one that cannot answer is a failed attempt. */
export const JUDGE_MODELS: ReadonlyArray<string> = ['haiku', 'sonnet']

const isClaude = (model: string) => /claude/i.test(model)

/**
 * Whether `model` is Anthropic's here: Claude Code lets the environment point these names at any model. Which service
 * carries the request (a gateway, a cloud provider) is the person's own Claude Code setup, as for all their sessions.
 */
async function isAnthropic($: EngineInterface, model: string): Promise<boolean> {
  const mapped = model === 'haiku' ? await $.env.get('ANTHROPIC_DEFAULT_HAIKU_MODEL') : await $.env.get('ANTHROPIC_DEFAULT_SONNET_MODEL')
  return !mapped || isClaude(mapped)
}

/** Sessions judged per start, so a long backlog spreads over starts and never holds anything up. */
const PER_RUN = 3
/** One model call, and the whole run: past either the call is cut off and counted as a failed attempt. */
const CALL_MS = 45_000
const RUN_MS = 3 * 60_000

type Ask = { ticket: string; system: string; prompt: string }

let running = false

/** The CLI's answer to `next`: the last line it printed (its installer may speak first), or null for nothing to judge. */
function askOf(stdout: string): Ask | null {
  try {
    const { ticket, system, prompt } = JSON.parse(stdout.trim().split('\n').pop()!) as Record<string, unknown>
    return [ticket, system, prompt].every(v => typeof v === 'string' && v !== '') ? ({ ticket, system, prompt } as Ask) : null
  } catch {
    return null
  }
}

type Completed = Awaited<ReturnType<EngineInterface['model']['complete']>> | undefined

/** The call that hands the CLI what came of asking: the raw reply, or a short code for why there is none. */
function outcomeOf(r: Completed): string[] {
  if (!r) return ['fail', '--reason=refused']
  if (!r.isAnswered) return ['fail', `--reason=${r.reason}`]
  if (r.model !== undefined && !isClaude(r.model)) return ['fail', '--reason=other-model']
  // `=`: a reply may open with a dash, which would read as a flag.
  return r.text.trim() ? ['record', `--response=${r.text}`] : ['fail', '--reason=empty-reply']
}

/**
 * Judge up to PER_RUN sessions, one at a time. The caller does not await this. An ask whose outcome never reaches the
 * CLI (this process ended) expires there as a failed attempt.
 */
export async function judgeUploads($: EngineInterface, model: string): Promise<void> {
  if (!JUDGE_MODELS.includes(model) || running) return
  running = true
  const stop = new AbortController()
  const deadline = $.clock.after(RUN_MS, () => stop.abort())
  try {
    if (!(await isAnthropic($, model))) return
    for (let i = 0; i < PER_RUN && !stop.signal.aborted; i++) {
      const { exitCode, stdout } = await hive($, ['upload', 'judge', 'next'])
      const ask = exitCode === 0 ? askOf(stdout) : null
      if (!ask) return
      const r = await $.model
        .complete({ model, system: ask.system, prompt: ask.prompt, effort: 'low', maxTokens: 300, timeoutMs: CALL_MS }, { signal: stop.signal })
        .catch(() => undefined)
      await hive($, ['upload', 'judge', ...outcomeOf(r), `--ticket=${ask.ticket}`])
    }
  } finally {
    deadline.cancel()
    running = false
  }
}
