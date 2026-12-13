<script setup lang="ts">
// One layout tree for every width: crossing the phone breakpoint only shows
// or hides the sider and the top bar, so the page (open dialogs, half-filled
// forms) is never rebuilt.
import { computed, h, onMounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { NAlert, NBadge, NButton, NDrawer, NDrawerContent, NDropdown, NMenu, NScrollbar, useDialog, useMessage, useThemeVars, type MenuOption } from 'naive-ui'
import logoUrl from '../assets/logo.svg'
import { api } from '../api/client'
import { pages } from '../pages'
import { taskShortageLine } from '../logic/space'
import { countByView } from '../logic/tasks'
import { applyQueueResponse, currentQueueSeq, queue, space, startLive } from '../stores/live'
import { tasks } from '../stores/tasks'
import { useIsMobile } from '../stores/ui'
import ConnectionBadge from './ConnectionBadge.vue'
import RiskNotice from './RiskNotice.vue'

const route = useRoute()
const router = useRouter()
const mobile = useIsMobile()
const theme = useThemeVars()
const dialog = useDialog()
const message = useMessage()
const drawer = ref(false)
const pausing = ref(false)

onMounted(startLive)

const counts = computed(() => countByView(tasks.values()))
const manualPaused = computed(() => queue.value.reasons.includes('manual'))
// Queued transcodes waiting for free space, shown on every page.
const shortages = computed(() => space.value.shortages)

const pauseOptions = [
  { key: 'pause', label: '暂停新任务' },
  { key: 'yield', label: '立即让路（中断当前任务）' },
]

const pauseReasonText = computed(() => {
  const reasons = queue.value.reasons
  const ab = queue.value.auto_busy
  const parts: string[] = []
  if (reasons.includes('manual')) parts.push('已手动暂停')
  if (reasons.includes('scheduled')) parts.push('当前不在允许运行时段内')
  if (reasons.includes('auto_busy')) {
    const details: string[] = []
    if (ab?.matched_processes?.length) {
      details.push(`外部进程（${ab.matched_processes.join('、')}）`)
    }
    if (ab?.external_cpu_pct !== null && ab?.external_cpu_pct !== undefined) {
      details.push(`外部 CPU 约 ${ab.external_cpu_pct}%`)
    }
    const base = details.length ? `检测到${details.join('，')}` : '检测到其他资源占用'
    const cooling = ab?.cooling_until ? '（冷却等待恢复中）' : ''
    const io =
      ab?.io_pressure_avg10 !== null && ab?.io_pressure_avg10 !== undefined
        ? `，IO 压力 ${ab.io_pressure_avg10.toFixed(1)}%`
        : ''
    parts.push(`${base}${cooling}${io}`)
  }
  const summary = parts.length ? parts.join('；') : '队列已暂停'
  return `${summary}，新任务暂不启动；自动监控仍会继续入队。`
})

async function ignoreAutoPause() {
  pausing.value = true
  const seq = currentQueueSeq()
  try {
    const res = await api.ignoreAutoPause({ minutes: 30 })
    applyQueueResponse(res, seq)
  } catch (e) {
    message.error(e instanceof Error ? e.message : String(e))
  } finally {
    pausing.value = false
  }
}

async function applyPause(paused: boolean, interrupt_running: boolean) {
  pausing.value = true
  const seq = currentQueueSeq()
  try {
    const res = await api.setQueuePause({ paused, interrupt_running })
    applyQueueResponse(res, seq)
  } catch (e) {
    message.error(e instanceof Error ? e.message : String(e))
  } finally {
    pausing.value = false
  }
}

function onSelectPause(key: string) {
  if (key === 'pause') {
    void applyPause(true, false)
    return
  }
  dialog.warning({
    title: '立即让路？',
    content: '将中断正在运行的任务并放回队列，恢复后从头开始。已进入发布阶段的任务会等待其完成。',
    positiveText: '立即让路',
    negativeText: '取消',
    onPositiveClick: () => applyPause(true, true),
  })
}

// Running/queued next to 任务, outputs awaiting a decision next to 监控.
const badgeFor = (path: string): { n: number; type: 'info' | 'warning' } | null => {
  if (path === '/tasks' && counts.value.active > 0) return { n: counts.value.active, type: 'info' }
  if (path === '/monitor' && counts.value.pending > 0) return { n: counts.value.pending, type: 'warning' }
  return null
}

const menuOptions = computed<MenuOption[]>(() =>
  pages.map((p) => ({
    key: p.path,
    label: () => {
      const b = badgeFor(p.path)
      return h('span', { class: 'menu-label' }, [
        p.title,
        b ? h(NBadge, { value: b.n, type: b.type, style: 'margin-left: 8px' }) : null,
      ])
    },
  })),
)
const active = computed(() => route.path)
const title = computed(() => (route.meta.title as string | undefined) ?? 'LumaPress')

watch(title, (t) => (document.title = `${t} · LumaPress`), { immediate: true })
watch(mobile, (m) => !m && (drawer.value = false))

function go(key: string) {
  drawer.value = false
  void router.push(key)
}
</script>

<template>
  <div class="shell">
    <aside v-if="!mobile" class="sider" :style="{ borderRight: `1px solid ${theme.dividerColor}` }">
      <div class="brand">
        <img :src="logoUrl" class="brand-logo" alt="LumaPress" />
        <span>LumaPress</span>
      </div>
      <NMenu :options="menuOptions" :value="active" @update:value="go" />
      <div class="sider-foot">
        <div class="queue-ctrl">
          <template v-if="manualPaused">
            <NButton size="small" type="primary" :loading="pausing" @click="applyPause(false, false)">
              恢复队列
            </NButton>
            <NButton size="small" secondary :loading="pausing" @click="onSelectPause('yield')">
              立即让路
            </NButton>
          </template>
          <NDropdown v-else trigger="click" :options="pauseOptions" @select="onSelectPause">
            <NButton size="small" secondary :loading="pausing">暂停队列 ▾</NButton>
          </NDropdown>
        </div>
        <ConnectionBadge />
      </div>
    </aside>
    <div class="main">
      <header
        v-if="mobile"
        class="mobile-header"
        :style="{ background: theme.bodyColor, borderBottom: `1px solid ${theme.dividerColor}` }"
      >
        <NButton quaternary size="small" aria-label="菜单" @click="drawer = true">☰</NButton>
        <span class="mobile-title">{{ title }}</span>
        <template v-if="manualPaused">
          <NButton size="tiny" type="primary" :loading="pausing" @click="applyPause(false, false)">
            恢复
          </NButton>
          <NButton size="tiny" secondary :loading="pausing" @click="onSelectPause('yield')">
            让路
          </NButton>
        </template>
        <NDropdown v-else trigger="click" :options="pauseOptions" @select="onSelectPause">
          <NButton size="tiny" secondary :loading="pausing">暂停</NButton>
        </NDropdown>
        <ConnectionBadge />
      </header>
      <NScrollbar class="scroll">
        <main class="content" :class="{ phone: mobile }">
          <h2 v-if="!mobile" class="page-title">{{ title }}</h2>
          <NAlert v-if="queue.paused" type="warning" title="队列已暂停" class="space-alert">
            <div>{{ pauseReasonText }}</div>
            <div v-if="queue.auto_busy?.detector_error" class="pause-err">
              资源检测异常：{{ queue.auto_busy.detector_error }}
            </div>
            <div v-if="queue.reasons.includes('manual') || queue.reasons.includes('auto_busy')" class="pause-actions">
              <NButton
                v-if="queue.reasons.includes('manual')"
                size="tiny"
                type="primary"
                :loading="pausing"
                @click="applyPause(false, false)"
              >
                恢复队列
              </NButton>
              <NButton
                v-if="queue.reasons.includes('auto_busy')"
                size="tiny"
                secondary
                :loading="pausing"
                @click="ignoreAutoPause"
              >
                临时忽略 30 分钟
              </NButton>
            </div>
          </NAlert>
          <NAlert
            v-else-if="queue.auto_busy?.detector_error"
            type="warning"
            title="自动让路检测异常"
            class="space-alert"
          >
            {{ queue.auto_busy.detector_error }}
          </NAlert>
          <NAlert v-else-if="shortages.length" type="warning" title="存储空间不足，部分转码任务在排队等待" class="space-alert">
            <div v-for="s in shortages" :key="s.volume">{{ taskShortageLine(s) }}</div>
            <div class="space-hint">
              每个文件按源片大小计算最坏情况，并留出设置中的保留空间。释放空间（如清空回收站、处理待确认的成品）后会自动继续。
            </div>
          </NAlert>
          <RouterView />
        </main>
      </NScrollbar>
    </div>
    <NDrawer v-model:show="drawer" placement="left" :width="220">
      <NDrawerContent body-content-style="padding: 0">
        <template #header>
          <span class="drawer-brand">
            <img :src="logoUrl" class="brand-logo" alt="LumaPress" />
            <span>LumaPress</span>
          </span>
        </template>
        <NMenu :options="menuOptions" :value="active" @update:value="go" />
      </NDrawerContent>
    </NDrawer>
    <RiskNotice />
  </div>
</template>

<style scoped>
.shell {
  display: flex;
  height: 100vh;
}
.sider {
  flex: 0 0 200px;
  display: flex;
  flex-direction: column;
}
.brand {
  display: flex;
  align-items: center;
  gap: 9px;
  padding: 18px 24px 10px;
  font-weight: 600;
  font-size: 17px;
}
.drawer-brand {
  display: inline-flex;
  align-items: center;
  gap: 9px;
}
.brand-logo {
  width: 24px;
  height: 24px;
  flex-shrink: 0;
}
.sider-foot {
  margin-top: auto;
  padding: 12px 24px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.queue-ctrl {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}
.pause-actions {
  margin-top: 8px;
  display: flex;
  gap: 8px;
}
.pause-err {
  margin-top: 4px;
  font-size: 12px;
  opacity: 0.85;
}
.main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
}
.scroll {
  flex: 1;
  min-height: 0;
}
.content {
  padding: 20px 28px;
  max-width: 1200px;
}
.content.phone {
  padding: 12px;
}
.page-title {
  margin: 0 0 16px;
  font-size: 20px;
  font-weight: 600;
}
.space-alert {
  margin-bottom: 16px;
}
.space-hint {
  margin-top: 4px;
  opacity: 0.75;
}
.mobile-header {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 8px 12px;
}
.mobile-title {
  flex: 1;
  font-weight: 600;
}
:deep(.menu-label) {
  display: inline-flex;
  align-items: center;
}
</style>
