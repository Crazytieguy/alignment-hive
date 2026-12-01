// tldr as a mod: each long assistant text block is drawn as a one-sentence
// Sonnet TL;DR with [ more ] to expand it. Only the drawing changes; the stored
// transcript and the model's context are untouched. /tldr toggles it globally.
import { atom, read, update, memberOf } from 'claude-code'
import type { EngineInterface, Register } from 'claude-code'
import { GUIDELINES, isLong, lineFor, parseArgs, wordCount } from './lib'

const isOn = atom({ plugin: 'tldr', key: 'isOn' } as const, true)
const line = atom({ plugin: 'tldr', key: 'line' } as const, '')
const isExpanded = atom({ plugin: 'tldr', key: 'isExpanded' } as const, false)
const isLearned = atom({ plugin: 'tldr', key: 'isLearned' } as const, false)
const isTurnRunning = atom({ plugin: 'tldr', key: 'isTurnRunning' } as const, false)

const FAIL = '!fail:'
const RETRY_MS = 60_000 // a failed summary is tried again on a redraw this long after
const SEND_AFTER_MS = 250 // past the render that asked: a call sent while its render is in flight is cut when a newer render supersedes it
const TRIES = 3 // an aborted call is sent again, drawn as summarizing meanwhile, before it shows as failed
const ABORT_RETRY_MS = 1_000
const MAX_RUNNING = 3

// Module state starts over on every reload; $.state and $.store survive it.
const started = new Set<string>() // ids queued or in flight; a summary that came back is in `line`, which a rewind can take away
const order: string[] = [] // long blocks in the order first drawn, for /tldr more|less
const drawnBefore = new Set<string>() // long blocks first drawn before this load's first turn: left alone
let hasTurnStarted = false
const queue: (() => Promise<void>)[] = []
let running = 0
// Ids of summaries kept with the transcript, oldest first, so a write past the engine's 256-value limit
// lets the oldest go. Rebuilt from the engine's restores on a resume; empty after a reload.
const kept = new Set<string>()

function keep(id: string) {
  kept.delete(id)
  kept.add(id)
}

function pump() {
  while (running < MAX_RUNNING && queue.length) {
    const job = queue.shift()!
    running++
    job().finally(() => {
      running--
      pump()
    })
  }
}

/** A summary, kept with the conversation; a failure is written for this session only, to be tried again. */
async function setLine($: EngineInterface, id: string, t: string) {
  const me = memberOf(line, { requestId: id })
  while (!t.startsWith(FAIL)) {
    try {
      await update($, me, () => t, { lasts: 'transcript' })
      return keep(id)
    } catch {
      const [oldest] = kept
      if (oldest === undefined) break // nothing of ours to let go: drawn now, summarized again after a resume
      kept.delete(oldest)
      await update($, memberOf(line, { requestId: oldest }), v => v) // written without lasts, it stops coming back
    }
  }
  await update($, me, () => t)
}

async function summarize($: EngineInterface, id: string, text: string, tries: number) {
  let t: string
  try {
    const r = await $.model.complete({
      model: 'sonnet',
      system: GUIDELINES,
      prompt: '<message>\n' + text + '\n</message>',
      effort: 'low',
      timeoutMs: 30000,
    })
    if (!r.isAnswered && r.reason === 'aborted' && tries < TRIES) {
      $.clock.after(ABORT_RETRY_MS, () => enqueue($, id, text, tries + 1))
      return
    }
    // An answer lineFor leaves empty (blank, or a bare label like "Summary:") counts as a failure,
    // so a redraw a minute later sends it again; saved as '', it would draw "summarizing…" forever.
    t = r.isAnswered ? (lineFor(r.text) || FAIL + 'empty answer') : FAIL + (r.reason ?? 'no answer')
  } catch (err) {
    t = FAIL + 'refused: ' + String(err) // the engine refused to send it (a blocked model, say)
  }
  await setLine($, id, t)
  await $.ui.log(`tldr ${id}: ${t}`, { to: 'debug' })
  if (t.startsWith(FAIL)) $.clock.after(RETRY_MS, () => started.delete(id))
  else started.delete(id) // a rewind that takes the summary away has the block summarized again
}

function enqueue($: EngineInterface, id: string, text: string, tries: number) {
  queue.push(() => summarize($, id, text, tries).catch(() => {}))
  pump()
}

/** Summarize a block's visible text, drawn after its turn ended: only then is it whole. */
function start($: EngineInterface, id: string, text: string) {
  if (started.has(id)) return
  started.add(id)
  // Sent from a timer, once the render that asked has settled: the turn's end redraws the block
  // several times in a few milliseconds, and a call sent during one is aborted when the next supersedes it.
  $.clock.after(SEND_AFTER_MS, () => enqueue($, id, text, 1))
}

async function setOn($: EngineInterface, value: boolean) {
  await $.store.set('enabled', value)
  await update($, isOn, () => value)
}

/** The person has used [ more ], [ less ] or /tldr: the inline hint retires for good. */
async function learn($: EngineInterface) {
  if (await read($, isLearned)) return
  await $.store.set('learned', true)
  await update($, isLearned, () => true)
}

async function setExpanded($: EngineInterface, id: string, value: boolean) {
  await update($, memberOf(isExpanded, { requestId: id }), () => value)
  await learn($)
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    const enabled = await $.store.get('enabled')
    await update($, isOn, () => enabled !== false)
    const learned = (await $.store.get('learned')) === true
    await update($, isLearned, () => learned)
    await $.command.register({ name: 'tldr', description: 'Collapse long replies to one sentence: /tldr toggles; on, off, more, less' })
    // Summaries were kept in the store by session id up to 0.1.9; they live in the transcript now.
    for (const key of await $.store.keys()) if (key === 'sessions' || key.startsWith('s/')) await $.store.delete(key)
    return next(e)
  })

  // A kept summary coming back (resume, fork, rewind) is the engine's write.
  on('state.set', { plugin: 'tldr', key: 'line' }, async ($, e, next) => {
    if (next.origin.plugin === 'engine' && e.lasts) keep(e.id)
    return next(e)
  })

  // A resume inside the process swaps in another conversation, whose kept summaries come back after this.
  on('session.end', async ($, e, next) => {
    kept.clear()
    return next(e)
  })

  // A block is whole once the turn that wrote it has ended. Surfaces draw a message under ids of
  // their own (the desktop's is not the stored row's uuid), so the turn's end is the signal, not
  // the stored row: flipping the atom redraws every pending block that read it, which starts its summary.
  // Subagents' and teammates' turns (e.agentId set) also raise turn.start and turn.complete; only
  // the main loop's draw the blocks summarized here.
  on('turn.start', async ($, e, next) => {
    if (!e.agentId) {
      hasTurnStarted = true
      await update($, isTurnRunning, () => true)
    }
    return next(e)
  })

  on('turn.complete', async ($, e, next) => {
    if (!e.agentId) await update($, isTurnRunning, () => false)
    return next(e)
  })

  on('command.run', { command: 'tldr' }, async ($, e) => {
    const what = parseArgs(e.args)
    await learn($)
    if (what === 'help') return { text: 'Usage: /tldr (toggle), /tldr on, /tldr off, /tldr more, /tldr less' }
    if (what === 'toggle' || what === 'on' || what === 'off') {
      const value = what === 'toggle' ? !(await read($, isOn)) : what === 'on'
      await setOn($, value)
      return { text: value ? 'tl;dr on: long replies collapse to one sentence; [ more ] expands one.' : 'tl;dr off: replies show in full.' }
    }
    if (!(await read($, isOn))) return { text: 'tl;dr is off; /tldr turns it on.' }
    const wantOpen = what === 'more'
    for (let i = order.length - 1; i >= 0; i--) {
      const me = { requestId: order[i]! }
      const t = await read($, memberOf(line, me))
      if (!t || t.startsWith(FAIL)) continue // drawn in full anyway
      if ((await read($, memberOf(isExpanded, me))) !== wantOpen) {
        await update($, memberOf(isExpanded, me), () => wantOpen)
        return { text: wantOpen ? 'Expanded the latest collapsed reply.' : 'Collapsed the latest expanded reply.' }
      }
    }
    return { text: wantOpen ? 'No collapsed reply to expand.' : 'No expanded reply to collapse.' }
  })

  on('ui.render', { component: 'AssistantMessage' }, async ($, e, next) => {
    const text = e.props.text
    if (e.props.isSummary || !isLong(text) || !(await read($, isOn))) return next(e)
    const id = e.requestId
    if (!order.includes(id)) {
      order.push(id)
      if (!hasTurnStarted) drawnBefore.add(id)
    }
    const t = await read($, memberOf(line, e))
    // Only a block still owed a summary reads the turn state, so a turn's start and end redraw those alone.
    const isOwed = (!t || t.startsWith(FAIL)) && !drawnBefore.has(id)
    const fin = isOwed && !(await read($, isTurnRunning))
    if (fin) start($, id, text)

    // No summary and none coming (its turn still running, or drawn before this load's first turn):
    // the engine's own drawing, untouched.
    if (!t && !fin) return next(e)

    const { Box, Text, Button, Markdown } = $.ui.resolve(e)
    const indent = e.surface === 'terminal' ? 2 : 0 // under the message text, past the bullet
    if (t.startsWith(FAIL)) {
      return (
        <Box flexDirection="column">
          {await next(e)}
          <Box paddingLeft={indent}>
            <Text dimColor>tl;dr unavailable: {t.slice(FAIL.length)}</Text>
          </Box>
        </Box>
      )
    }
    if (await read($, memberOf(isExpanded, e))) {
      return (
        <Box flexDirection="column">
          {await next(e)}
          <Box marginTop={1} paddingLeft={indent}>
            <Button key="less" label="less" dimColor onPress={() => setExpanded($, id, false)} />
          </Box>
        </Box>
      )
    }
    const bullet = e.surface === 'terminal' ? (e.props.isFirstOfReply ? '⏺ ' : '  ') : ''
    const learned = await read($, isLearned)
    return (
      <Box flexDirection="column" marginTop={1}>
        <Box flexDirection="row">
          {bullet ? <Text>{bullet}</Text> : null}
          {t ? <Text dimColor>tl;dr</Text> : null}
          <Box flexGrow={1} flexShrink={1} marginLeft={t ? 1 : 0}>
            {/* Drawn as the reply's own text is: its links, code spans and emphasis. */}
            {t ? <Markdown text={t} /> : <Text dimColor italic>summarizing…</Text>}
          </Box>
        </Box>
        <Box marginTop={1} paddingLeft={indent}>
          <Button key="more" label={`more · ${wordCount(text)} words`} dimColor onPress={() => setExpanded($, id, true)} />
          {learned ? null : <Text dimColor>  /tldr turns collapsing off</Text>}
        </Box>
      </Box>
    )
  })
}
