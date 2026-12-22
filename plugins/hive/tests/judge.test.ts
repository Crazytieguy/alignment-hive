import type { On } from 'claude-code'
import { describe, expect, mock, test } from 'claude-code/testing'

import { JUDGE_MODELS } from '../hooks/judge'

// The judge is a courier (hooks/judge.tsx): the CLI builds the prompt and reads the answer. These tests hold what the
// courier itself must do: ask only the named Anthropic model, never twice for one session, never wait on the model
// before the session starts, and report every outcome, a failure included, to the CLI.

const NOW = Date.parse('2026-10-20T15:30:00Z')
const SESSION = 'abcd1234-0000-4000-8000-000000000000'
const usage = { input_tokens: 10, output_tokens: 10, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }
declare const setTimeout: (run: () => void, ms: number) => void
const settle = () => new Promise<void>(resolve => setTimeout(resolve, 20))

const ASK = { ticket: 'T1', system: 'SYSTEM PROMPT', prompt: 'SESSION PROMPT' }

function world(on: On) {
  const clock = mock.clock(on, { now: NOW })
  const calls: Array<string[]> = []
  const models: Array<{ model: string; system: unknown; prompt: unknown; timeoutMs?: number }> = []
  const state = {
    // What `hive upload judge next` prints; a function of the call number so a test can run dry.
    next: (_n: number): unknown => ASK,
    nextExit: 0,
    hold: false,
    answer: { isAnswered: true, text: '{"verdict":"upload","reason":"fine"}', usage } as Record<string, unknown>,
    nexts: 0,
    env: {} as Record<string, string>,
  }
  on('session.start', async (_$, e) => ({ cwd: e.cwd }))
  on('session.id', async () => ({ value: SESSION }))
  on('session.root', async () => ({ value: '/tmp/project' }))
  on('env.get', async (_$, e) => ({ value: state.env[e.name] }) as never)
  on('process.run', async (_$, e) => {
    const args = e.argv.slice(2)
    calls.push(args)
    let stdout = '{}'
    let exitCode = 0
    if (args[0] === 'notices') stdout = JSON.stringify({ notices: [], isSessionKnown: true })
    if (args[0] === 'upload' && args[1] === 'judge' && args[2] === 'next') {
      stdout = JSON.stringify(state.next(state.nexts++))
      exitCode = state.nextExit
    }
    return { value: { exitCode, stdout, stderr: '', isStdoutTruncated: false } } as never
  })
  on('model.complete', async (_$, e) => {
    models.push({ model: e.model, system: e.system, prompt: e.prompt, timeoutMs: e.timeoutMs })
    if (state.hold) {
      await clock.sleep(e.timeoutMs ?? 0)
      return { value: { isAnswered: false, reason: 'aborted', usage } } as never
    }
    return { value: state.answer } as never
  })
  on('ui.log', async () => ({ value: undefined }) as never)
  on('ui.status', async () => ({ value: undefined }) as never)
  const judgeCalls = () => calls.filter(c => c[0] === 'upload' && c[1] === 'judge')
  return { clock, calls, models, state, judgeCalls }
}

const start = ($: { session: { start: (i: never) => Promise<unknown> } }) => $.session.start({ cwd: '/tmp/project', surface: 'terminal', isInteractive: true } as never)
const flag = (call: string[] | undefined, name: string) => call?.find(a => a.startsWith(`${name}=`))?.slice(name.length + 1)

describe('the upload judge', () => {
  test('the models it may ask are Anthropic names, and nothing else', () => {
    expect([...JUDGE_MODELS]).toEqual(['haiku', 'sonnet'])
  })

  test('off by default: the CLI is not asked and no model is', async ($, on) => {
    const { clock, judgeCalls, models } = world(on)
    await start($)
    await clock.advance(1)
    await settle()
    expect(judgeCalls()).toEqual([])
    expect(models).toEqual([])
  })

  test('a model that is not on the list is never asked, whatever the option says', { options: { uploadJudgeModel: 'gpt-6.2-sol' } }, async ($, on) => {
    const { clock, judgeCalls, models } = world(on)
    await start($)
    await clock.advance(1)
    await settle()
    expect(judgeCalls()).toEqual([])
    expect(models).toEqual([])
  })

  test('named: the CLI says nothing to judge and no model is asked', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, models, state } = world(on)
    state.next = () => ({})
    await start($)
    await clock.advance(1)
    await settle()
    expect(judgeCalls()).toEqual([['upload', 'judge', 'next']])
    expect(models).toEqual([])
  })

  test('named: the CLI\'s prompt goes to that model as it is, and the raw answer goes back to the CLI', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, models, state } = world(on)
    state.next = n => (n === 0 ? ASK : {})
    await start($)
    await clock.advance(1)
    await settle()
    expect(models).toEqual([{ model: 'haiku', system: 'SYSTEM PROMPT', prompt: 'SESSION PROMPT', timeoutMs: 45_000 }])
    const record = judgeCalls().find(c => c[2] === 'record')
    expect(record).toEqual(['upload', 'judge', 'record', '--response={"verdict":"upload","reason":"fine"}', '--ticket=T1'])
  })

  test('the courier does not read the answer: a reply that is not the contract goes to the CLI as it is', { options: { uploadJudgeModel: 'sonnet' } }, async ($, on) => {
    const { clock, judgeCalls, state } = world(on)
    state.next = n => (n === 0 ? ASK : {})
    state.answer = { isAnswered: true, text: 'Sure! upload it.', usage }
    await start($)
    await clock.advance(1)
    await settle()
    expect(flag(judgeCalls().find(c => c[2] === 'record'), '--response')).toBe('Sure! upload it.')
  })

  test('a model that cannot answer is a failed attempt: reported, and no other model is tried', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, models, state } = world(on)
    state.next = n => (n === 0 ? ASK : {})
    state.answer = { isAnswered: false, reason: 'api-error', status: 404, usage }
    await start($)
    await clock.advance(1)
    await settle()
    expect(models.map(m => m.model)).toEqual(['haiku'])
    expect(judgeCalls().some(c => c[2] === 'record')).toBe(false)
    const fail = judgeCalls().find(c => c[2] === 'fail')
    expect(flag(fail, '--reason')).toBe('api-error')
    expect(flag(fail, '--ticket')).toBe('T1')
  })

  test('a name the environment points at another vendor\'s model is never asked', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, models, state } = world(on)
    state.env = { ANTHROPIC_DEFAULT_HAIKU_MODEL: 'gpt-6.2-sol' }
    await start($)
    await clock.advance(1)
    await settle()
    expect(judgeCalls()).toEqual([])
    expect(models).toEqual([])
  })

  test('an answer that came from another vendor\'s model is a failed attempt', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, state } = world(on)
    state.next = n => (n === 0 ? ASK : {})
    state.answer = { ...state.answer, model: 'gpt-6.2-sol' }
    await start($)
    await clock.advance(1)
    await settle()
    expect(judgeCalls().some(c => c[2] === 'record')).toBe(false)
    expect(flag(judgeCalls().find(c => c[2] === 'fail'), '--reason')).toBe('other-model')
  })

  test('an empty answer is a failed attempt, not a verdict', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, state } = world(on)
    state.next = n => (n === 0 ? ASK : {})
    state.answer = { isAnswered: true, text: '  ', usage }
    await start($)
    await clock.advance(1)
    await settle()
    expect(judgeCalls().some(c => c[2] === 'record')).toBe(false)
    expect(judgeCalls().some(c => c[2] === 'fail')).toBe(true)
  })

  test('a model that never answers does not hold the session start, and is reported failed once its time is up', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, judgeCalls, models, state } = world(on)
    state.next = n => (n === 0 ? ASK : {})
    state.hold = true
    // The start returns while the model is still thinking: the clock has not moved.
    await start($)
    await clock.advance(1)
    await settle()
    expect(models).toHaveLength(1)
    expect(judgeCalls().some(c => c[2] === 'fail')).toBe(false)
    await clock.advance(46_000)
    await settle()
    expect(judgeCalls().find(c => c[2] === 'fail')).toBeDefined()
    expect(judgeCalls().some(c => c[2] === 'record')).toBe(false)
  })

  test('at most three sessions are judged at a start, however many wait', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, models, state } = world(on)
    state.next = n => ({ ...ASK, ticket: `T${n}` })
    await start($)
    await clock.advance(1)
    await settle()
    expect(models).toHaveLength(3)
  })

  test('a CLI that fails to answer asks no model', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, models, state } = world(on)
    state.nextExit = 1
    await start($)
    await clock.advance(1)
    await settle()
    expect(models).toEqual([])
  })

  test('an ask missing a field asks no model', { options: { uploadJudgeModel: 'haiku' } }, async ($, on) => {
    const { clock, models, state } = world(on)
    state.next = () => ({ ...ASK, system: '' })
    await start($)
    await clock.advance(1)
    await settle()
    expect(models).toEqual([])
  })
})
