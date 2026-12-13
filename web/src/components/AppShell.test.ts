import { afterEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h, nextTick, onUnmounted } from 'vue'
import { flushPromises, mount } from '@vue/test-utils'
import { createMemoryHistory, createRouter } from 'vue-router'
import { NDialogProvider, NMessageProvider } from 'naive-ui'

// No server in tests: the shell's SSE connection is a no-op.
vi.mock('../stores/live', async () => {
  const { shallowRef } = await import('vue')
  return {
    startLive: () => {},
    connection: shallowRef('open'),
    space: shallowRef({ shortages: [], waiting_tasks: [] }),
    queue: shallowRef({ paused: false, reasons: [] }),
    currentQueueSeq: () => 0,
    applyQueueResponse: () => {},
  }
})

// The risk notice reads the server settings; it has its own test.
vi.mock('./RiskNotice.vue', () => ({ default: { render: () => null } }))

import AppShell from './AppShell.vue'
import { queue } from '../stores/live'

/** A matchMedia whose answer the test flips. */
function fakeMedia(initial: boolean) {
  const listeners = new Set<(e: { matches: boolean }) => void>()
  const media = {
    matches: initial,
    addEventListener: (_: string, fn: (e: { matches: boolean }) => void) => listeners.add(fn),
    removeEventListener: (_: string, fn: (e: { matches: boolean }) => void) => listeners.delete(fn),
  }
  vi.stubGlobal('matchMedia', () => media)
  return (matches: boolean) => {
    media.matches = matches
    listeners.forEach((fn) => fn({ matches }))
  }
}

afterEach(() => vi.unstubAllGlobals())

describe('AppShell', () => {
  it('keeps the page mounted when the width crosses the phone breakpoint', async () => {
    const setMobile = fakeMedia(false)
    let unmounted = 0
    const Page = defineComponent({
      setup() {
        onUnmounted(() => unmounted++)
        return () => h('div', { class: 'page' }, 'page body')
      },
    })
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: '/tasks', component: Page, meta: { title: '任务' } }],
    })
    await router.push('/tasks')
    const w = mount(
      defineComponent({ setup: () => () => h(NMessageProvider, () => h(NDialogProvider, () => h(AppShell))) }),
      { global: { plugins: [router] } },
    )
    await flushPromises()
    expect(w.find('.page').exists()).toBe(true)
    expect(w.find('aside').exists()).toBe(true)

    setMobile(true)
    await nextTick()
    expect(w.find('aside').exists()).toBe(false)
    expect(w.find('header').exists()).toBe(true)
    setMobile(false)
    await nextTick()
    expect(w.find('.page').exists()).toBe(true)
    expect(unmounted).toBe(0)
  })

  it('shows pause banner and resume button when queue is paused', async () => {
    fakeMedia(false)
    queue.value = { paused: true, reasons: ['manual'] }
    const Page = defineComponent({ setup: () => () => h('div', 'page') })
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: '/tasks', component: Page, meta: { title: '任务' } }],
    })
    await router.push('/tasks')
    const w = mount(
      defineComponent({ setup: () => () => h(NMessageProvider, () => h(NDialogProvider, () => h(AppShell))) }),
      { global: { plugins: [router] } },
    )
    await flushPromises()
    expect(w.text()).toContain('队列已暂停')
    expect(w.text()).toContain('恢复队列')
    queue.value = { paused: false, reasons: [] }
  })

  it('shows matched processes and temporary ignore button for auto_busy', async () => {
    fakeMedia(false)
    queue.value = {
      paused: true,
      reasons: ['auto_busy'],
      auto_busy: { matched_processes: ['ffmpeg'], cooling_until: null, ignored_until: null, detector_error: null },
    }
    const Page = defineComponent({ setup: () => () => h('div', 'page') })
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: '/tasks', component: Page, meta: { title: '任务' } }],
    })
    await router.push('/tasks')
    const w = mount(
      defineComponent({ setup: () => () => h(NMessageProvider, () => h(NDialogProvider, () => h(AppShell))) }),
      { global: { plugins: [router] } },
    )
    await flushPromises()
    expect(w.text()).toContain('检测到外部进程（ffmpeg）')
    expect(w.text()).toContain('临时忽略 30 分钟')
    queue.value = { paused: false, reasons: [] }
  })

  it('shows scheduled window and external CPU diagnostics when present', async () => {
    fakeMedia(false)
    queue.value = {
      paused: true,
      reasons: ['auto_busy', 'scheduled'],
      auto_busy: {
        matched_processes: [],
        cooling_until: null,
        ignored_until: null,
        detector_error: null,
        external_cpu_pct: 80,
        io_pressure_avg10: 12.5,
      },
    }
    const Page = defineComponent({ setup: () => () => h('div', 'page') })
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: '/tasks', component: Page, meta: { title: '任务' } }],
    })
    await router.push('/tasks')
    const w = mount(
      defineComponent({ setup: () => () => h(NMessageProvider, () => h(NDialogProvider, () => h(AppShell))) }),
      { global: { plugins: [router] } },
    )
    await flushPromises()
    expect(w.text()).toContain('当前不在允许运行时段内')
    expect(w.text()).toContain('外部 CPU 约 80%')
    expect(w.text()).toContain('IO 压力 12.5%')
    queue.value = { paused: false, reasons: [] }
  })
})
