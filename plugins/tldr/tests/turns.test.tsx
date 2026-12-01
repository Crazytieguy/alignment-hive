import type { On } from 'claude-code'
import { expect, mock, test } from 'claude-code/testing'
import type { Engine, MockClock } from 'claude-code/testing'

// A summary is sent from a timer once a block is drawn, and is drawn when it comes back; a test
// moves the clock and waits it out. setTimeout is the test runner's, outside the mods' library.
declare const setTimeout: (run: () => void, ms: number) => void
const settle = (ms = 20) => new Promise<void>(resolve => setTimeout(resolve, ms))
async function eventually<T>(clock: MockClock, find: () => Promise<T | undefined>) {
  for (let i = 0; i < 100; i++) {
    const found = await find()
    if (found !== undefined) return found
    await clock.advance(500)
    await settle()
  }
  return undefined
}

const LONG = Array(120).fill('word').join(' ') + '\nsecond line'
const SUMMARY = /A short summary\./

type Answer = { isAnswered: true; text: string } | { isAnswered: false; reason: 'aborted' }
const SENTENCE: Answer = { isAnswered: true, text: 'A short summary.' }
const ABORTED: Answer = { isAnswered: false, reason: 'aborted' }

/**
 * The engine beneath tldr; summary requests are answered in turn from `answers`, the last one repeating.
 * Summaries written to last with the transcript are tracked in `kept`, refused past `keepAtMost` as the engine does.
 * `rewind(id)` takes a summary away as a rewind past the turn that kept it does, until it is written again.
 */
function fakeEngine(on: On, answers: Answer[] = [SENTENCE], { keepAtMost = 256, store = new Map<string, unknown>() } = {}) {
  const clock = mock.clock(on)
  let asked = 0
  const kept = new Set<string>()
  const rewound = new Set<string>()
  on('state.get', { plugin: 'tldr', key: 'line' }, async (_$, e, next) => {
    const held = await next(e)
    return rewound.has(e.id) && held.value ? { value: { ...held.value, value: undefined } } : held
  })
  on('state.set', { plugin: 'tldr', key: 'line' }, async (_$, e, next) => {
    rewound.delete(e.id)
    if (!e.lasts) kept.delete(e.id)
    else if (!kept.has(e.id) && kept.size >= keepAtMost) return { deny: 'a plugin keeps at most ' + keepAtMost + ' values' } as never
    else kept.add(e.id)
    return next(e)
  })
  on('session.start', async (_$, e) => ({ cwd: e.cwd }))
  on('store.get', async (_$, e) => ({ value: store.get(e.key) }) as never)
  on('store.set', async (_$, e) => {
    store.set(e.key, e.value)
    return { value: undefined } as never
  })
  on('store.delete', async (_$, e) => {
    store.delete(e.key)
    return { value: undefined } as never
  })
  on('store.keys', async () => ({ value: [...store.keys()] }) as never)
  on('command.register', async () => ({ value: undefined }) as never)
  on('ui.log', async () => ({ value: undefined }) as never)
  on('turn.start', async (_$, e) => ({ turnId: e.turnId }) as never)
  on('turn.complete', async () => ({ text: '' }) as never)
  on('ui.render', async (_$, e) => ({ type: 'Text', props: {}, children: [(e.props as { text: string }).text] }) as never)
  on('model.complete', async () => {
    const answer = answers[Math.min(asked++, answers.length - 1)]!
    return { value: { ...answer, usage: { input_tokens: 1, output_tokens: 1 } } } as never
  })
  return { clock, asked: () => asked, kept, rewind: (id: string) => rewound.add(id) }
}

const draw = (requestId: string) => ({
  plugin: 'tldr',
  surface: 'terminal' as const,
  component: 'AssistantMessage' as const,
  props: { text: LONG, isFirstOfReply: true } as never,
  requestId,
})

test("a subagent's turn starting after the main turn ended does not hold back a summary", async ($, on) => {
  const { clock } = fakeEngine(on)
  await $.session.start({ cwd: '/tmp/project', surface: 'terminal', isInteractive: true } as never)
  await $.turn.start({ text: 'hi', turnId: 't1' } as never)
  await $.turn.complete({ reason: 'answer', answer: 'done', durationMs: 1, isAborted: false, turnId: 't1' } as never)
  await $.turn.start({ text: 'background work', agentId: 'a1', turnId: 't2' } as never)

  const ui = await $.ui.mount(draw('r1'))
  expect(await eventually(clock, () => ui.find({ type: 'Markdown', text: SUMMARY }))).toBeDefined()
  await ui.unmount()
})

test("a subagent's turn is not this load's first turn: blocks drawn before the main loop's are left alone", async ($, on) => {
  const { clock } = fakeEngine(on)
  await $.session.start({ cwd: '/tmp/project', surface: 'terminal', isInteractive: true } as never)
  await $.turn.start({ text: 'background work', agentId: 'a1', turnId: 't3' } as never)

  const ui = await $.ui.mount(draw('r2'))
  await $.turn.start({ text: 'hi', turnId: 't4' } as never)
  await $.turn.complete({ reason: 'answer', answer: 'done', durationMs: 1, isAborted: false, turnId: 't4' } as never)
  await clock.advance(5_000)
  await settle(500)
  expect(await ui.find({ type: 'Markdown', text: SUMMARY })).toBeUndefined()
  expect(await ui.find({ type: 'Text', text: /summarizing/ })).toBeUndefined()
  await ui.unmount()
})

/** A main-loop turn starts and ends; its start and end redraw the blocks still owed a summary. */
async function finishTurn($: Engine, turnId: string) {
  await $.turn.start({ text: 'hi', turnId } as never)
  await $.turn.complete({ reason: 'answer', answer: 'done', durationMs: 1, isAborted: false, turnId } as never)
}

/** A finished turn whose long block is drawn: its summary is owed. */
async function drawFinished($: Engine, requestId: string) {
  await $.session.start({ cwd: '/tmp/project', surface: 'terminal', isInteractive: true } as never)
  await finishTurn($, 't' + requestId)
  return $.ui.mount(draw(requestId))
}

test('a summary cut short (its render superseded while the call was sent) is sent again, not shown as failed', async ($, on) => {
  const engine = fakeEngine(on, [ABORTED, SENTENCE])
  const ui = await drawFinished($, 'r5')
  expect(await eventually(engine.clock, () => ui.find({ type: 'Markdown', text: SUMMARY }))).toBeDefined()
  expect(engine.asked()).toBe(2)
  expect(await ui.find({ type: 'Text', text: /unavailable/ })).toBeUndefined()
  await ui.unmount()
})

test('a summary aborted on every try shows as unavailable', async ($, on) => {
  const engine = fakeEngine(on, [ABORTED])
  const ui = await drawFinished($, 'r6')
  expect(await eventually(engine.clock, () => ui.find({ type: 'Text', text: /tl;dr unavailable: aborted/ }))).toBeDefined()
  expect(engine.asked()).toBe(3)
  await ui.unmount()
})

for (const [what, text] of [
  ['blank', '  \n'],
  ['only a prefix', 'Summary:'],
] as const) {
  test(`an answer that is ${what} shows as unavailable, not as summarizing forever`, async ($, on) => {
    const engine = fakeEngine(on, [{ isAnswered: true, text }])
    const ui = await drawFinished($, 'r7-' + what)
    expect(await eventually(engine.clock, () => ui.find({ type: 'Text', text: /tl;dr unavailable: empty answer/ }))).toBeDefined()
    expect(engine.asked()).toBe(1)
    await ui.unmount()
  })
}

test('a block whose answer was empty is summarized again on a redraw a minute later', async ($, on) => {
  const engine = fakeEngine(on, [{ isAnswered: true, text: '' }, SENTENCE])
  const ui = await drawFinished($, 'r8')
  expect(await eventually(engine.clock, () => ui.find({ type: 'Text', text: /tl;dr unavailable/ }))).toBeDefined()
  await engine.clock.advance(60_000)
  await settle()
  await finishTurn($, 't8b')
  expect(await eventually(engine.clock, () => ui.find({ type: 'Markdown', text: SUMMARY }))).toBeDefined()
  expect(engine.asked()).toBe(2)
  await ui.unmount()
})

test('a summary a rewind takes away is sent again, not left summarizing', async ($, on) => {
  const engine = fakeEngine(on)
  const first = await drawFinished($, 'r11')
  expect(await eventually(engine.clock, () => first.find({ type: 'Markdown', text: SUMMARY }))).toBeDefined()
  await first.unmount()
  engine.rewind('r11')
  const ui = await $.ui.mount(draw('r11'))
  expect(await eventually(engine.clock, () => ui.find({ type: 'Markdown', text: SUMMARY }))).toBeDefined()
  expect(engine.asked()).toBe(2)
  await ui.unmount()
})

test("past the engine's limit the oldest kept summary is let go, still drawn this session", async ($, on) => {
  const engine = fakeEngine(on, [SENTENCE], { keepAtMost: 2 })
  await $.session.start({ cwd: '/tmp/project', surface: 'terminal', isInteractive: true } as never)
  await finishTurn($, 't10')
  const uis = []
  for (const id of ['r10a', 'r10b', 'r10c']) {
    const ui = await $.ui.mount(draw(id))
    expect(await eventually(engine.clock, () => ui.find({ type: 'Markdown', text: SUMMARY }))).toBeDefined()
    uis.push(ui)
  }
  expect([...engine.kept]).toEqual(['r10b', 'r10c'])
  expect(await uis[0]!.find({ type: 'Markdown', text: SUMMARY })).toBeDefined()
  for (const ui of uis) await ui.unmount()
})

test('summaries the store kept by session id before are cleared at start', async ($, on) => {
  const store = new Map<string, unknown>([['s/abc', { r1: 'A summary.' }], ['sessions', ['abc']], ['enabled', true], ['learned', true]])
  fakeEngine(on, [SENTENCE], { store })
  await $.session.start({ cwd: '/tmp/project', surface: 'terminal', isInteractive: true } as never)
  expect([...store.keys()].sort()).toEqual(['enabled', 'learned'])
})
