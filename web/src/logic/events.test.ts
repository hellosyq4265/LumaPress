import { describe, expect, it } from 'vitest'
import type { ServerEvent } from '../api/types'
import {
  connectEvents,
  webSocketSource,
  type ConnectionState,
  type EventSourceLike,
  type Transport,
  type WebSocketLike,
} from './events'

class FakeSource implements EventSourceLike {
  readyState = 0
  onopen: ((ev: Event) => unknown) | null = null
  onerror: ((ev: Event) => unknown) | null = null
  closed = false
  listeners = new Map<string, ((ev: MessageEvent) => void)[]>()
  constructor(readonly transport: Transport) {}
  addEventListener(type: string, fn: (ev: MessageEvent) => void) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), fn])
  }
  close() {
    this.closed = true
    this.readyState = 2
  }
  emit(type: string, data: unknown) {
    const ev = { data: typeof data === 'string' ? data : JSON.stringify(data) } as MessageEvent
    this.listeners.get(type)?.forEach((f) => f(ev))
  }
  fail() {
    this.onerror?.(new Event('error'))
  }
}

/** Defaults: ready within 5 s, quiet 20 s, retest after 120 s, polls every 4 s;
 * SSE only unless `transports` says otherwise. */
function setup(transports: Transport[] = ['sse']) {
  const sources: FakeSource[] = []
  const events: ServerEvent[] = []
  const states: ConnectionState[] = []
  const timers = new Map<number, { fn: () => void; ms: number }>()
  let next = 0
  let resyncs = 0
  let polls = 0
  const stop = connectEvents(
    {
      event: (e) => events.push(e),
      resync: () => resyncs++,
      state: (s) => states.push(s),
      poll: () => polls++,
    },
    {
      transports,
      create: (transport) => {
        const s = new FakeSource(transport)
        sources.push(s)
        return s
      },
      pollMs: 4000,
      setTimer: (fn, ms) => {
        timers.set(++next, { fn, ms })
        return next
      },
      clearTimer: (id) => timers.delete(id as number),
    },
  )
  /** Runs the pending timer of `ms` (it must exist). */
  const fire = (ms: number) => {
    const hit = [...timers].find(([, t]) => t.ms === ms)
    if (!hit) throw new Error(`no ${ms} ms timer; pending: ${[...timers.values()].map((t) => t.ms)}`)
    timers.delete(hit[0])
    hit[1].fn()
  }
  const pending = () => [...timers.values()].map((t) => t.ms).sort((a, b) => a - b)
  return {
    sources,
    events,
    states,
    stop,
    fire,
    pending,
    last: () => sources[sources.length - 1],
    resyncs: () => resyncs,
    polls: () => polls,
  }
}

describe('connectEvents', () => {
  it('reloads on ready and lagged, and forwards events', () => {
    const t = setup()
    const s = t.last()
    expect(s.transport).toBe('sse')
    expect(t.states).toEqual(['connecting'])
    s.emit('ready', {})
    expect(t.states).toEqual(['connecting', 'open'])
    expect(t.resyncs()).toBe(1)
    s.emit('task_deleted', { event: 'task_deleted', id: 4 })
    s.emit('queue_status', { event: 'queue_status', status: { paused: true, reasons: ['manual'] } })
    s.emit('task_progress', 'not json')
    expect(t.events).toEqual([
      { event: 'task_deleted', id: 4 },
      { event: 'queue_status', status: { paused: true, reasons: ['manual'] } },
    ])
    s.emit('lagged', { missed: 3 })
    expect(t.resyncs()).toBe(2)
  })

  it('reopens a failed stream itself, polling meanwhile', () => {
    const t = setup()
    t.last().emit('ready', {})
    t.last().fail()
    expect(t.states.at(-1)).toBe('reconnecting')
    expect(t.sources[0].closed).toBe(true)
    // Retry after 3 s; polling would start at 5 s.
    expect(t.pending()).toEqual([3000, 5000])
    t.fire(3000)
    expect(t.sources).toHaveLength(2)
    t.last().emit('ready', {})
    expect(t.states.at(-1)).toBe('open')
    expect(t.resyncs()).toBe(2)
    expect(t.polls()).toBe(0)
    // Only the quiet watchdog is left.
    expect(t.pending()).toEqual([20000])
  })

  it('polls instead of a stream held back by a proxy, and tries it again later', () => {
    const t = setup()
    // A buffering proxy: nothing arrives within 5 s.
    t.fire(5000)
    expect(t.states.at(-1)).toBe('polling')
    expect(t.polls()).toBe(1)
    expect(t.sources[0].closed).toBe(true)
    expect(t.pending()).toEqual([4000, 120000])
    t.fire(4000)
    expect(t.polls()).toBe(2)
    // The retest is held back too: still polling, never shown as live.
    t.fire(120000)
    expect(t.sources).toHaveLength(2)
    t.fire(5000)
    expect(t.sources[1].closed).toBe(true)
    expect(t.states.every((s) => s !== 'open')).toBe(true)
    // The proxy was fixed: the next retest is live and polling stops.
    t.fire(120000)
    t.last().emit('ready', {})
    expect(t.states.at(-1)).toBe('open')
    expect(t.pending()).toEqual([20000])
  })

  it('keeps polling when ready only comes in a late burst', () => {
    const t = setup()
    t.fire(5000)
    expect(t.states.at(-1)).toBe('polling')
    // The proxy's buffer fills: ready and a backlog arrive at once.
    t.sources[0].emit('ready', {})
    t.sources[0].emit('task_progress', { event: 'task_progress', id: 1 })
    expect(t.states.at(-1)).toBe('polling')
    expect(t.events).toEqual([])
    expect(t.resyncs()).toBe(0)
    t.fire(4000)
    expect(t.polls()).toBe(2)
  })

  it('stays open while pings come, and reconnects when the stream goes silent', () => {
    const t = setup()
    t.last().emit('ready', {})
    expect(t.pending()).toEqual([20000])
    t.last().emit('ping', {})
    t.last().emit('task_progress', { event: 'task_progress', id: 1 })
    expect(t.pending()).toEqual([20000])
    expect(t.states.at(-1)).toBe('open')
    t.fire(20000)
    expect(t.states.at(-1)).toBe('reconnecting')
    expect(t.sources[0].closed).toBe(true)
    t.fire(0)
    expect(t.sources).toHaveLength(2)
    t.last().emit('ready', {})
    expect(t.states.at(-1)).toBe('open')
  })

  it('uses the WebSocket first, and SSE when the upgrade is refused', () => {
    const t = setup(['ws', 'sse'])
    expect(t.last().transport).toBe('ws')
    t.last().emit('ready', {})
    expect(t.states).toEqual(['connecting', 'open'])

    const u = setup(['ws', 'sse'])
    u.last().fail()
    // Straight to SSE, without waiting or showing "reconnecting".
    expect(u.pending()).toEqual([0])
    u.fire(0)
    expect(u.sources).toHaveLength(2)
    expect(u.sources[0].closed).toBe(true)
    expect(u.last().transport).toBe('sse')
    expect(u.states).toEqual(['connecting', 'connecting'])
    u.last().emit('ready', {})
    expect(u.states.at(-1)).toBe('open')
    expect(u.pending()).toEqual([20000])
    // A dropped stream reconnects with the transport that worked.
    u.last().fail()
    u.fire(3000)
    expect(u.last().transport).toBe('sse')
  })

  it('tries SSE when the WebSocket is held back, and polls only when both are', () => {
    const t = setup(['ws', 'sse'])
    t.fire(5000)
    t.fire(0)
    expect(t.last().transport).toBe('sse')
    expect(t.polls()).toBe(0)
    t.fire(5000)
    expect(t.states.at(-1)).toBe('polling')
    expect(t.polls()).toBe(1)
    expect(t.pending()).toEqual([4000, 120000])
    // The retest starts over with the WebSocket.
    t.fire(120000)
    expect(t.last().transport).toBe('ws')
    t.last().emit('ready', {})
    expect(t.states.at(-1)).toBe('open')
    expect(t.pending()).toEqual([20000])
  })

  it('waits before another round when every transport fails', () => {
    const t = setup(['ws', 'sse'])
    t.last().fail()
    t.fire(0)
    t.last().fail()
    expect(t.sources).toHaveLength(2)
    expect(t.states.at(-1)).toBe('reconnecting')
    expect(t.pending()).toEqual([3000, 5000])
    t.fire(3000)
    expect(t.last().transport).toBe('ws')
  })

  it('closes for good when stopped', () => {
    const t = setup()
    t.last().fail()
    t.stop()
    expect(t.sources[0].closed).toBe(true)
    expect(t.pending()).toEqual([])
  })
})

class FakeWebSocket implements WebSocketLike {
  readyState = 0
  onopen: ((ev: Event) => unknown) | null = null
  onmessage: ((ev: MessageEvent) => unknown) | null = null
  onclose: ((ev: CloseEvent) => unknown) | null = null
  closed = false
  close() {
    this.closed = true
    this.readyState = 3
  }
  receive(data: string) {
    this.onmessage?.({ data } as MessageEvent)
  }
}

describe('webSocketSource', () => {
  it('dispatches each message under its event name, and reports a close as an error', () => {
    const ws = new FakeWebSocket()
    const s = webSocketSource(ws)
    const got: [string, string][] = []
    for (const name of ['ready', 'task_deleted']) {
      s.addEventListener(name, (ev) => got.push([name, ev.data]))
    }
    let errors = 0
    s.onerror = () => errors++
    ws.receive('{"event":"ready"}')
    ws.receive('{"event":"task_deleted","id":4}')
    ws.receive('{"event":"ping"}')
    ws.receive('not json')
    expect(got).toEqual([
      ['ready', '{"event":"ready"}'],
      ['task_deleted', '{"event":"task_deleted","id":4}'],
    ])
    s.close()
    expect(ws.closed).toBe(true)
    expect(s.readyState).toBe(2)
    ws.onclose?.({} as CloseEvent)
    expect(errors).toBe(1)
  })
})
