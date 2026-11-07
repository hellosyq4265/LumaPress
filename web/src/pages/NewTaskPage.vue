<script setup lang="ts">
// New transcode: one file, a folder batch, or a folder recommended per
// subfolder (ADR 0015). The server previews before anything is queued —
// route, expected losses, protective skips, earlier attempts for a file;
// queued and skipped files for a folder, and its 小组 when recommending.
import { computed, h, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import {
  NAlert,
  NButton,
  NCheckbox,
  NCollapse,
  NCollapseItem,
  NForm,
  NFormItem,
  NInput,
  NInputGroup,
  NInputNumber,
  NProgress,
  NRadioButton,
  NRadioGroup,
  NSpace,
  NSpin,
  useDialog,
  useMessage,
} from 'naive-ui'
import { api } from '../api/client'
import type { BatchPreview, CandidateStrategy, Preview, ScanProgress } from '../api/types'
import PathPicker from '../components/PathPicker.vue'
import ProfileSelect from '../components/ProfileSelect.vue'
import RoutePlanView from '../components/RoutePlanView.vue'
import { errorMessage, isApiError } from '../logic/errors'
import { STRATEGY_LABEL, baseName, groupLabel } from '../logic/format'
import { adviseOnPreview, attemptLine, groupSkipped, groupTree, relativeTo } from '../logic/preview'
import { formatBitrate } from '../logic/recommend'
import { newScanId, scanView } from '../logic/scan'
import { SPACE_NOTE, estimateLine, shortEstimates } from '../logic/space'
import { onScanProgress } from '../stores/live'
import { system } from '../stores/resources'

type Mode = 'file' | 'dir' | 'group'

const router = useRouter()
const message = useMessage()
const dialog = useDialog()
system.use()

const mode = ref<Mode>('file')
const path = ref('')
const dir = ref('')
const profileId = ref<string | null>(null)
const force = ref(false)
const recursive = ref(true)
const includeAttempted = ref(false)
const picker = ref(false)
// Recommending per subfolder: the base profile is required.
const targetVmaf = ref(95)
const strategy = ref<CandidateStrategy>('cheapest')
const grouped = computed(() => mode.value === 'group')
const scorer = computed(() => system.data.value?.scorer ?? null)

const filePreview = ref<Preview | null>(null)
const batchPreview = ref<BatchPreview | null>(null)
const previewError = ref<string | null>(null)
const previewing = ref(false)
const submitting = ref(false)

const target = computed(() => (mode.value === 'file' ? path.value : dir.value).trim())

// A folder's preview and submission report progress under an id of ours;
// events for an older request are ignored.
const scan = ref<ScanProgress | null>(null)
let scanId: string | null = null
onScanProgress((p) => {
  if (p.scan_id === scanId) scan.value = p
})
function startScan(): string {
  scan.value = null
  scanId = newScanId()
  return scanId
}
const scanBar = computed(() =>
  mode.value !== 'file' && (previewing.value || submitting.value) ? scanView(scan.value, submitting.value) : null,
)

// Previews follow the form, debounced; a late answer for an old input is dropped.
let generation = 0
let timer: ReturnType<typeof setTimeout> | undefined
watch(
  [mode, target, profileId, force, recursive, includeAttempted, targetVmaf, strategy],
  () => {
    clearTimeout(timer)
    generation++
    scanId = null
    scan.value = null
    filePreview.value = null
    batchPreview.value = null
    previewError.value = null
    if (!target.value || (grouped.value && (!profileId.value || !targetVmaf.value))) return
    previewing.value = true
    timer = setTimeout(runPreview, 500)
  },
)

async function runPreview() {
  const mine = generation
  try {
    if (mode.value === 'file') {
      const p = await api.preview({ path: target.value, profile_id: profileId.value, force: force.value })
      if (mine === generation) filePreview.value = p
    } else {
      const p = await api.previewBatch({ ...batchRequest(), scan_id: startScan() })
      if (mine === generation) batchPreview.value = p
    }
  } catch (e) {
    if (mine === generation) previewError.value = errorMessage(e)
  } finally {
    if (mine === generation) previewing.value = false
  }
}

/** The folder batch the form describes; recommending per subfolder always takes subfolders. */
function batchRequest() {
  return {
    dir: target.value,
    profile_id: profileId.value,
    recursive: grouped.value || recursive.value,
    force: force.value,
    include_attempted: includeAttempted.value,
    group_recommend: grouped.value ? { target_vmaf: targetVmaf.value, strategy: strategy.value } : null,
  }
}

const advice = computed(() => (filePreview.value ? adviseOnPreview(filePreview.value, force.value) : null))
const skipGroups = computed(() => (batchPreview.value ? groupSkipped(batchPreview.value.skipped) : []))
// Volumes the batch may not fit on: its tasks would wait in the queue.
const shortSpace = computed(() => (batchPreview.value ? shortEstimates(batchPreview.value.space) : []))
const tree = computed(() => (batchPreview.value?.groups ? groupTree(batchPreview.value) : []))
const groupCount = computed(() => batchPreview.value?.groups?.length ?? 0)
// HDR and Dolby Vision 小组 are scored through a display proxy that needs libplacebo.
const proxyMissing = computed(
  () => !!scorer.value?.available && !scorer.value.hdr_proxy && tree.value.some((d) => d.groups.some((g) => g.range !== 'SDR')),
)

function confirmSubmit() {
  const batch = mode.value !== 'file'
  const short = batch ? shortSpace.value : advice.value?.shortSpace ? [advice.value.shortSpace] : []
  if (short.length === 0) {
    void submit()
    return
  }
  dialog.warning({
    title: '存储空间可能不足',
    content: () =>
      h('div', [
        ...short.map((e) => h('div', estimateLine(e, batch))),
        h('div', { style: 'margin-top: 8px' }, SPACE_NOTE),
        h('div', { style: 'margin-top: 8px' }, '仍要加入队列吗？'),
      ]),
    positiveText: '仍然加入',
    negativeText: '取消',
    onPositiveClick: () => void submit(),
  })
}

const canSubmit = computed(() => {
  if (previewing.value || submitting.value) return false
  if (mode.value === 'file') return !!advice.value?.canSubmit
  if (grouped.value && !scorer.value?.available) return false
  return (batchPreview.value?.files.length ?? 0) > 0
})
const submitLabel = computed(() => {
  const files = batchPreview.value?.files.length ?? 0
  if (mode.value === 'file') return '开始转码'
  if (grouped.value) return `先推荐 ${groupCount.value} 个小组，再转码 ${files} 个文件`
  return `加入队列（${files} 个文件）`
})

async function submit(withForce = force.value) {
  submitting.value = true
  try {
    if (mode.value === 'file') {
      const r = await api.createTask({ source: 'manual', path: target.value, profile_id: profileId.value, force: withForce })
      message.success(`已加入队列（任务 #${r.tasks[0]?.id}）`)
      void router.push('/tasks')
    } else {
      const r = await api.createTask({
        source: 'folder_batch',
        ...batchRequest(),
        force: withForce,
        // Only what the preview listed: the folder is not walked again.
        files: batchPreview.value?.files,
        scan_id: startScan(),
      })
      const skipped = r.skipped.length ? `，跳过 ${r.skipped.length} 个` : ''
      if (grouped.value) {
        const groups = r.tasks.filter((t) => t.type === 'recommend').length
        message.success(`批次 #${r.batch_id}：${groups} 个小组先推荐，${r.tasks.length - groups} 个文件等待推荐${skipped}`)
      } else {
        message.success(`批次 #${r.batch_id}：${r.tasks.length} 个文件已加入队列${skipped}`)
      }
      void router.push({ path: '/tasks', query: r.batch_id ? { batch: String(r.batch_id) } : {} })
    }
  } catch (e) {
    // The preview should have caught it; the file may have changed since.
    if (isApiError(e, 'already_processed') && !withForce) {
      dialog.warning({
        title: '这个文件已被处理过',
        content: `${e.message}。仍要处理吗？`,
        positiveText: '仍然处理',
        negativeText: '取消',
        onPositiveClick: () => {
          force.value = true
          void submit(true)
        },
      })
    } else {
      message.error(errorMessage(e), { duration: 6000 })
    }
  } finally {
    submitting.value = false
  }
}

function picked(p: string) {
  if (mode.value === 'file') path.value = p
  else dir.value = p
}
</script>

<template>
  <div class="page">
    <NForm label-placement="top" :show-feedback="false" class="form">
      <NFormItem label="转码对象">
        <div>
          <NRadioGroup v-model:value="mode">
            <NRadioButton value="file">单个文件</NRadioButton>
            <NRadioButton value="dir">整个文件夹</NRadioButton>
            <NRadioButton value="group">按子文件夹推荐</NRadioButton>
          </NRadioGroup>
          <div v-if="grouped" class="hint">
            每个直接放视频的文件夹按分辨率和动态范围分成小组。每个小组用码率最高的文件挑 4 段 × 10
            秒样片，只用基础方案自己的预设搜索质量值，按候选策略自动选定后转码这组的全部文件；推荐排在转码前面。样片上节省不到最低节省比例的小组不转码。
          </div>
        </div>
      </NFormItem>
      <NFormItem :label="mode === 'file' ? '视频文件' : '文件夹'">
        <NInputGroup>
          <NInput
            v-if="mode === 'file'"
            v-model:value="path"
            clearable
            placeholder="/vol1/影视/电影.mkv"
          />
          <NInput v-else v-model:value="dir" clearable placeholder="/vol1/影视/剧集" />
          <NButton @click="picker = true">浏览…</NButton>
        </NInputGroup>
      </NFormItem>
      <NFormItem :label="grouped ? '基础方案（必选）' : '配置方案'">
        <ProfileSelect v-model:value="profileId" :clearable="!grouped" :required="grouped" />
      </NFormItem>
      <template v-if="grouped">
        <NFormItem label="目标 VMAF">
          <NInputNumber v-model:value="targetVmaf" :min="1" :max="100" :step="0.5" style="width: 160px" />
        </NFormItem>
        <NFormItem label="候选策略">
          <NRadioGroup v-model:value="strategy">
            <NRadioButton v-for="(label, key) in STRATEGY_LABEL" :key="key" :value="key">{{ label }}</NRadioButton>
          </NRadioGroup>
        </NFormItem>
      </template>
      <NFormItem v-if="mode !== 'file'" label="选项">
        <NSpace vertical :size="6">
          <NCheckbox v-if="!grouped" v-model:checked="recursive">包含子文件夹</NCheckbox>
          <NCheckbox v-model:checked="includeAttempted">包含同一方案尝试过的文件</NCheckbox>
          <NCheckbox v-model:checked="force">强制处理已处理过的文件</NCheckbox>
        </NSpace>
      </NFormItem>
      <NFormItem v-else-if="advice?.needsForce || force" label="选项">
        <NCheckbox v-model:checked="force">强制处理（忽略已处理标记）</NCheckbox>
      </NFormItem>
    </NForm>

    <NAlert v-if="grouped && scorer && !scorer.available" type="error" class="note">
      <template #header>评分运行时不可用，不能推荐</template>
      {{ scorer.ffmpeg }}：{{ scorer.error }}。请在「设置与诊断」里填写评分运行时的 ffmpeg（带 libvmaf）。
    </NAlert>
    <NAlert v-if="grouped && target && !profileId" type="info" title="选一个基础方案后预览小组" class="note" />

    <div v-if="target" class="preview">
      <div v-if="scanBar" class="scan">
        <NProgress
          type="line"
          :percentage="scanBar.percent ?? 0"
          :show-indicator="scanBar.percent !== null"
          :processing="scanBar.percent === null"
        />
        <div class="scan-text">{{ scanBar.text }}</div>
      </div>
      <NSpin :show="previewing && !scanBar">
        <NAlert v-if="previewError" type="error" :title="previewError" />

        <template v-else-if="filePreview && advice">
          <NAlert v-for="n in advice.notes" :key="n.title" :type="n.kind" :title="n.title" class="note">
            {{ n.text }}
          </NAlert>
          <div v-if="filePreview.plan" class="block">
            <div class="block-title">将会这样处理</div>
            <RoutePlanView :plan="filePreview.plan" />
          </div>
          <NCollapse v-if="filePreview.attempts.length" class="block">
            <NCollapseItem :title="`以往的尝试（${filePreview.attempts.length}）`" name="a">
              <div v-for="a in filePreview.attempts" :key="a.id" class="line">
                {{ attemptLine(a, filePreview.fingerprint) }}
              </div>
            </NCollapseItem>
          </NCollapse>
        </template>

        <template v-else-if="batchPreview && batchPreview.groups">
          <NAlert :type="batchPreview.files.length ? 'success' : 'warning'" class="note">
            <template #header>
              将推荐 {{ groupCount }} 个小组，转码 {{ batchPreview.files.length }} 个文件<template v-if="batchPreview.skipped.length">，跳过 {{ batchPreview.skipped.length }} 个</template>
            </template>
            这些转码跳过「转码前预判收益」：收益已由这组的样片判断。
          </NAlert>
          <NAlert v-if="proxyMissing" type="warning" title="HDR 小组的推荐会失败" class="note">
            {{ scorer?.hdr_proxy_error }}。HDR 和杜比视界样片要经 libplacebo 显示代理评分。
          </NAlert>
          <NAlert v-if="shortSpace.length" type="warning" title="存储空间可能不足" class="note">
            <div v-for="e in shortSpace" :key="e.volume">{{ estimateLine(e) }}</div>
            <div class="why">{{ SPACE_NOTE }}</div>
          </NAlert>
          <div v-for="d in tree" :key="d.dir" class="dir" :class="{ gray: d.gray }">
            <div class="dir-name mono">{{ d.dir === batchPreview.dir ? '（所选文件夹）' : relativeTo(batchPreview.dir, d.dir) }}</div>
            <div v-for="g in d.groups" :key="g.representative" class="line">
              {{ groupLabel(g) }} · {{ g.files.length }} 个文件 · 代表
              <span class="mono">{{ baseName(g.representative) }}</span>（{{ g.bitrate ? formatBitrate(g.bitrate) : '码率未知' }}）
            </div>
            <div v-if="d.skipped.length" class="line why">
              跳过：<template v-for="(k, i) in d.skipped" :key="k.code">{{ i ? ' · ' : '' }}{{ k.label }} {{ k.count }}</template>
            </div>
          </div>
          <NCollapse v-if="skipGroups.length" class="block">
            <NCollapseItem v-for="g in skipGroups" :key="g.code" :title="`${g.label}（${g.files.length}）`" :name="g.code">
              <div v-for="s in g.files" :key="s.path" class="line">
                <span class="mono">{{ relativeTo(batchPreview.dir, s.path) }}</span>
                <span v-if="s.message" class="why"> — {{ s.message }}</span>
              </div>
            </NCollapseItem>
          </NCollapse>
        </template>

        <template v-else-if="batchPreview">
          <NAlert :type="batchPreview.files.length ? 'success' : 'warning'" class="note">
            <template #header>
              将加入 {{ batchPreview.files.length }} 个文件<template v-if="batchPreview.skipped.length">，跳过 {{ batchPreview.skipped.length }} 个</template>
            </template>
            加入队列的文件运行时仍会逐个判断路线，不支持的会被保护性跳过。
          </NAlert>
          <NAlert v-if="shortSpace.length" type="warning" title="存储空间可能不足" class="note">
            <div v-for="e in shortSpace" :key="e.volume">{{ estimateLine(e) }}</div>
            <div class="why">{{ SPACE_NOTE }}</div>
          </NAlert>
          <NCollapse class="block">
            <NCollapseItem v-if="batchPreview.files.length" :title="`将加入的文件（${batchPreview.files.length}）`" name="files">
              <div v-for="f in batchPreview.files" :key="f" class="line mono">{{ relativeTo(batchPreview.dir, f) }}</div>
            </NCollapseItem>
            <NCollapseItem v-for="g in skipGroups" :key="g.code" :title="`${g.label}（${g.files.length}）`" :name="g.code">
              <div v-for="s in g.files" :key="s.path" class="line">
                <span class="mono">{{ relativeTo(batchPreview.dir, s.path) }}</span>
                <span v-if="s.message" class="why"> — {{ s.message }}</span>
              </div>
            </NCollapseItem>
          </NCollapse>
        </template>

        <div v-else class="placeholder" />
      </NSpin>
    </div>

    <div class="submit">
      <NButton type="primary" size="large" :disabled="!canSubmit" :loading="submitting" @click="confirmSubmit">
        {{ submitLabel }}
      </NButton>
    </div>

    <PathPicker v-model:show="picker" :mode="mode === 'file' ? 'file' : 'dir'" :start="target" @pick="picked" />
  </div>
</template>

<style scoped>
.page {
  max-width: 760px;
}
.form {
  display: flex;
  flex-direction: column;
  gap: 16px;
}
.preview {
  margin-top: 20px;
}
.scan {
  margin-bottom: 12px;
}
.scan-text {
  margin-top: 4px;
  font-size: 13px;
  opacity: 0.7;
}
.note {
  margin-bottom: 10px;
}
.block {
  margin-top: 12px;
}
.block-title {
  font-weight: 600;
  margin-bottom: 6px;
}
.line {
  font-size: 13px;
  padding: 2px 0;
  word-break: break-all;
}
.mono {
  font-family: ui-monospace, monospace;
  font-size: 12px;
}
.why {
  opacity: 0.7;
}
.hint {
  margin-top: 6px;
  font-size: 12px;
  opacity: 0.65;
}
.dir {
  margin-top: 10px;
}
.dir.gray {
  opacity: 0.45;
}
.dir-name {
  font-weight: 600;
}
.placeholder {
  min-height: 60px;
}
.submit {
  margin-top: 20px;
}
</style>
