// The frontend's half of the diagnostic log in src-tauri/src/trace.rs: how
// long each command took, frames that froze the window, clicks and focus
// changes, so a slow moment in the log has its cause next to it. Does
// nothing unless the app was started with GITGUD_TRACE set.
import { invoke as tauriInvoke, type InvokeArgs } from '@tauri-apps/api/core'

let on = false
let pending: string[] = []
let flushing: ReturnType<typeof setTimeout> | null = null

const SEND_EVERY_MS = 300

export function trace(kind: string, what: string) {
  if (!on) return
  pending.push(`${kind} ${what}`)
  flushing ??= setTimeout(flush, SEND_EVERY_MS)
}

function flush() {
  flushing = null
  if (pending.length === 0) return
  const lines = pending
  pending = []
  tauriInvoke('trace_log', { lines }).catch(() => {})
}

/** Every command the app runs goes through here, timed when tracing. */
export async function invoke<T>(cmd: string, args?: InvokeArgs): Promise<T> {
  if (!on) return tauriInvoke<T>(cmd, args)
  const start = performance.now()
  let outcome = 'ok'
  try {
    return await tauriInvoke<T>(cmd, args)
  } catch (e) {
    outcome = 'failed'
    throw e
  } finally {
    trace(
      'invoke',
      `${(performance.now() - start).toFixed(1)}ms ${cmd} ${outcome}`,
    )
  }
}

/** A short name for what was clicked: its text, title or tag. */
function describe(target: EventTarget | null): string {
  const el =
    target instanceof Element
      ? (target.closest('button, a, [role], li, tr') ?? target)
      : null
  if (!el) return '?'
  const label =
    el.getAttribute('aria-label') ??
    el.getAttribute('title') ??
    (el.textContent ?? '').trim().replace(/\s+/g, ' ')
  return `${el.tagName.toLowerCase()} "${label.slice(0, 60)}"`
}

/** Turns tracing on when the app was started with it. */
export async function startTrace() {
  try {
    on = await tauriInvoke<boolean>('trace_enabled')
  } catch {
    // Tests and the browser preview have no such command.
    on = false
  }
  if (!on) return

  trace(
    'ui',
    `${navigator.userAgent} ${innerWidth}x${innerHeight}@${devicePixelRatio}`,
  )

  // Chromium (WebView2 on Windows) reports frames over 50ms; WebKit doesn't,
  // so measure frame gaps there too.
  if (PerformanceObserver.supportedEntryTypes?.includes('longtask')) {
    new PerformanceObserver((list) => {
      for (const e of list.getEntries()) {
        trace('longtask', `${e.duration.toFixed(0)}ms`)
      }
    }).observe({ type: 'longtask', buffered: true })
  }
  let last = performance.now()
  const frame = (now: number) => {
    const gap = now - last
    // A hidden window gets no frames at all; that's not a freeze.
    if (gap > 200 && document.visibilityState === 'visible') {
      trace('frame-gap', `${gap.toFixed(0)}ms`)
    }
    last = now
    requestAnimationFrame(frame)
  }
  requestAnimationFrame(frame)

  addEventListener('click', (e) => trace('click', describe(e.target)), true)
  addEventListener(
    'keydown',
    (e) => trace('key', e.key.length === 1 ? 'char' : e.key),
    true,
  )
  addEventListener('focus', () => trace('focus', 'window'))
  addEventListener('blur', () => trace('blur', 'window'))
  document.addEventListener('visibilitychange', () =>
    trace('visibility', document.visibilityState),
  )
}
