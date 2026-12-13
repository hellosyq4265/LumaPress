// The single event stream: a WebSocket on api/ws, or SSE on api/events, which
// carry the same events. The server sends `ready` first on every (re)connect
// and `lagged` when this client missed events; both mean "reload what you
// show", because events may have been missed. While idle it sends `ping` every
// few seconds, so silence means the stream is stuck.
//
// A reverse proxy that buffers responses (seen: the router in front of a
// domain name) holds SSE back: `ready` comes late or never, and events after
// it arrive in bursts whenever the proxy's buffer fills. It cannot do that to
// a WebSocket, so that is tried first; SSE stays for proxies that refuse the
// upgrade. A stream counts as live only if `ready` comes within a few seconds
// of opening it. Otherwise the page tries the other transport, and when
// neither is live it polls every few seconds and tries again a while later.
import type { ServerEvent } from '../api/types'

/** The parts of EventSource used here (tests pass a fake). */
export interface EventSourceLike {
  readonly readyState: number
  onopen: ((ev: Event) => unknown) | null
  onerror: ((ev: Event) => unknown) | null
  addEventListener(type: string, listener: (ev: MessageEvent) => void): void
  close(): void
}

/** A WebSocket view of `EventSourceLike` needs only these. */
export interface WebSocketLike {
  readonly readyState: number
  onopen: ((ev: Event) => unknown) | null
  onmessage: ((ev: MessageEvent) => unknown) | null
  onclose: ((ev: CloseEvent) => unknown) | null
  close(): void
}

/**
 * A WebSocket on api/ws seen as an EventSource: each message is dispatched
 * under its `event` field. Closing, for whatever reason, is an error: the
 * stream is meant to stay open.
 */
export function webSocketSource(ws: WebSocketLike): EventSourceLike {
  const listeners = new Map<string, ((ev: MessageEvent) => void)[]>()
  const source: EventSourceLike = {
    // CLOSING and CLOSED are both EventSource's CLOSED.
    get readyState() {
      return Math.min(ws.readyState, 2)
    },
    onopen: null,
    onerror: null,
    addEventListener(type, listener) {
      listeners.set(type, [...(listeners.get(type) ?? []), listener])
    },
    close: () => ws.close(),
  }
  ws.onopen = (ev) => source.onopen?.(ev)
  ws.onmessage = (ev) => {
    let name: unknown
    try {
      name = JSON.parse(ev.data).event
    } catch {
      return
    }
    if (typeof name === 'string') listeners.get(name)?.forEach((f) => f(ev))
  }
  ws.onclose = (ev) => source.onerror?.(ev)
  return source
}

/** `path` relative to the page, as a ws: or wss: URL. */
function wsUrl(path: string): string {
  const u = new URL(path, location.href)
  u.protocol = u.protocol === 'https:' ? 'wss:' : 'ws:'
  return u.href
}

/** How the events come. */
export type Transport = 'ws' | 'sse'

const createTransport = (t: Transport): EventSourceLike =>
  t === 'ws'
    ? webSocketSource(new WebSocket(wsUrl('api/ws')))
    : (new EventSource('api/events') as EventSourceLike)

export type ConnectionState = 'connecting' | 'open' | 'reconnecting' | 'polling'

export interface EventHandlers {
  event(e: ServerEvent): void
  /** After `ready` (each connect) and `lagged`. */
  resync(): void
  state(s: ConnectionState): void
  /** While the stream is not open: reload what changes on its own. */
  poll?(): void
}

export const EVENT_NAMES = [
  'task_created',
  'task_updated',
  'task_deleted',
  'batch_created',
  'scan_progress',
  'task_progress',
  'config_changed',
  'monitor_status',
  'space_status',
  'queue_status',
] as const satisfies readonly ServerEvent['event'][]

export interface ConnectOptions {
  /** Tried in this order until one gets `ready` in time. */
  transports?: Transport[]
  create?: (t: Transport) => EventSourceLike
  /** Delay before reopening a stream that failed. */
  retryMs?: number
  /** `ready` later than this after opening: the stream is held back. */
  readyMs?: number
  /** Nothing at all (pings included) for this long after `ready`: reconnect. */
  quietMs?: number
  /** After a held-back stream, wait this long before trying it again. */
  retestMs?: number
  /** After a failure, wait this long before polling. */
  pollAfterMs?: number
  /** Between polls. */
  pollMs?: number
  setTimer?: (fn: () => void, ms: number) => unknown
  clearTimer?: (t: unknown) => void
}

/** Opens the stream; returns a function that closes it for good. */
export function connectEvents(h: EventHandlers, opts: ConnectOptions = {}): () => void {
  const transports =
    opts.transports ?? (typeof WebSocket === 'undefined' ? ['sse'] : (['ws', 'sse'] as Transport[]))
  const create = opts.create ?? createTransport
  const retryMs = opts.retryMs ?? 3000
  const readyMs = opts.readyMs ?? 5000
  const quietMs = opts.quietMs ?? 20000
  const retestMs = opts.retestMs ?? 120000
  const pollAfterMs = opts.pollAfterMs ?? 5000
  const pollMs = opts.pollMs ?? 5000
  const setTimer = opts.setTimer ?? ((fn, ms) => setTimeout(fn, ms))
  const clearTimer = opts.clearTimer ?? ((t) => clearTimeout(t as ReturnType<typeof setTimeout>))

  let source: EventSourceLike | null = null
  let reopenTimer: unknown = null
  let watchdog: unknown = null
  let stopped = false
  let pollTimer: unknown = null
  let polling = false
  // The transport being opened, the one that got `ready` last (reconnects
  // start there) and how many were tried since then or since a full round.
  let current = 0
  let working = 0
  let tried = 0

  // While polling, the badge says so instead of "connecting" over and over.
  const report = (s: ConnectionState) => h.state(polling ? 'polling' : s)

  const tick = () => {
    pollTimer = null
    if (stopped) return
    if (!polling) {
      polling = true
      h.state('polling')
    }
    h.poll?.()
    pollTimer = setTimer(tick, pollMs)
  }
  const schedulePoll = () => {
    if (h.poll && pollTimer === null && !stopped) pollTimer = setTimer(tick, pollAfterMs)
  }
  const pollNow = () => {
    if (!h.poll || polling || stopped) return
    if (pollTimer !== null) clearTimer(pollTimer)
    tick()
  }
  const stopPolling = () => {
    if (pollTimer !== null) clearTimer(pollTimer)
    pollTimer = null
    polling = false
  }

  const clearWatchdog = () => {
    if (watchdog !== null) clearTimer(watchdog)
    watchdog = null
  }
  /** Closes the current stream and opens a new one after `ms`. */
  const reopenIn = (ms: number) => {
    clearWatchdog()
    source?.close()
    source = null
    if (reopenTimer === null && !stopped) reopenTimer = setTimer(open, ms)
  }

  /** A stream failed before `ready`: opens the next transport now, if this
   * round has one left. */
  const tryNext = () => {
    if (tried >= transports.length) {
      tried = 0
      current = working
      return false
    }
    current = (current + 1) % transports.length
    reopenIn(0)
    return true
  }

  const open = () => {
    reopenTimer = null
    tried++
    const s = create(transports[current])
    source = s
    let ready = false
    report('connecting')

    const watch = (ms: number) => {
      clearWatchdog()
      watchdog = setTimer(() => {
        watchdog = null
        if (source !== s) return
        if (ready) {
          // Went silent: the connection is stuck somewhere.
          report('reconnecting')
          schedulePoll()
          reopenIn(0)
        } else {
          // Held back by a proxy; what it lets through later is stale.
          if (tryNext()) return
          pollNow()
          reopenIn(retestMs)
        }
      }, ms)
    }
    watch(readyMs)
    const alive = () => {
      if (source === s && ready) watch(quietMs)
    }

    s.addEventListener('ready', () => {
      if (source !== s) return
      ready = true
      working = current
      tried = 0
      alive()
      stopPolling()
      h.state('open')
      h.resync()
    })
    s.addEventListener('ping', alive)
    s.addEventListener('lagged', () => {
      if (source !== s) return
      alive()
      h.resync()
    })
    for (const name of EVENT_NAMES) {
      s.addEventListener(name, (ev) => {
        if (source !== s) return
        alive()
        let data: unknown
        try {
          data = JSON.parse(ev.data)
        } catch {
          return
        }
        h.event(data as ServerEvent)
      })
    }
    s.onerror = () => {
      if (stopped || source !== s) return
      if (!ready && tryNext()) return
      report('reconnecting')
      schedulePoll()
      // Reopened here rather than by the browser, so each attempt's `ready`
      // deadline counts from when it started.
      reopenIn(retryMs)
    }
  }

  open()
  return () => {
    stopped = true
    if (reopenTimer !== null) clearTimer(reopenTimer)
    clearWatchdog()
    stopPolling()
    source?.close()
  }
}
