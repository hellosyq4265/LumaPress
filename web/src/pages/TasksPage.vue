<script setup lang="ts">
// The one task queue (decisions doc): running and queued first, then what
// awaits a decision, then history. Phones get the same list with cancel only.
// A 小组's recommendation (ADR 0015) carries its transcodes beneath it.
import { computed, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { NAlert, NButton, NEmpty, NSpin, NTab, NTabs, NTag } from 'naive-ui'
import TaskCard from '../components/TaskCard.vue'
import TaskDetail from '../components/TaskDetail.vue'
import { errorMessage } from '../logic/errors'
import { stateCounts } from '../logic/format'
import { FOLDED_CARDS, countByView, foldQueue, unitsIn, type Unit, type View } from '../logic/tasks'
import { loadMoreFinished, moreFinished, tasks, tasksError, tasksLoaded } from '../stores/tasks'
import { useIsMobile } from '../stores/ui'

const route = useRoute()
const router = useRouter()
const mobile = useIsMobile()

const VIEWS: { key: View; label: string; empty: string }[] = [
  { key: 'active', label: '进行中', empty: '没有排队或运行中的任务' },
  { key: 'pending', label: '待确认', empty: '没有等待确认的成品或待选择的推荐' },
  { key: 'finished', label: '已结束', empty: '还没有结束的任务' },
]

// View, batch filter and open task live in the URL so links and Back work.
const view = computed<View>(() => {
  const v = route.query.view
  return v === 'pending' || v === 'finished' ? v : 'active'
})
const batch = computed(() => (route.query.batch ? Number(route.query.batch) : null))
const openId = computed(() => (route.query.task ? Number(route.query.task) : null))

function setQuery(q: Record<string, string | undefined>) {
  void router.replace({ query: { ...route.query, ...q } })
}

const counts = computed(() => countByView(tasks.values()))
const list = computed(() => {
  const all = unitsIn(tasks.values(), view.value)
  return batch.value === null ? all : all.filter((u) => u.task.batch_id === batch.value)
})
const current = computed(() => VIEWS.find((v) => v.key === view.value)!)

// A long queue folds to its first cards; history pages instead.
const unfolded = ref(false)
watch([view, batch], () => (unfolded.value = false))
const folded = computed(() =>
  view.value === 'active' ? foldQueue(list.value, unfolded.value) : { shown: list.value, hidden: 0 },
)

// A 小组's transcodes fold to a count; running ones and those awaiting a
// decision always show.
const openGroups = ref(new Set<number>())
function toggleGroup(id: number) {
  const s = new Set(openGroups.value)
  if (!s.delete(id)) s.add(id)
  openGroups.value = s
}
function shownMembers(u: Unit) {
  return openGroups.value.has(u.task.id) ? u.members : u.members.filter((t) => t.state === 'running' || t.state === 'pending')
}

const loadingMore = ref(false)
const moreError = ref<string | null>(null)
async function more() {
  loadingMore.value = true
  moreError.value = null
  try {
    await loadMoreFinished()
  } catch (e) {
    moreError.value = errorMessage(e)
  } finally {
    loadingMore.value = false
  }
}
</script>

<template>
  <NTabs :value="view" type="line" @update:value="(v: View) => setQuery({ view: v === 'active' ? undefined : v })">
    <NTab v-for="v in VIEWS" :key="v.key" :name="v.key">
      {{ v.label }}<span v-if="v.key !== 'finished' && counts[v.key]" class="count">{{ counts[v.key] }}</span>
    </NTab>
  </NTabs>

  <div v-if="batch !== null" class="filter">
    <NTag closable @close="setQuery({ batch: undefined })">只看批次 #{{ batch }}</NTag>
  </div>

  <NAlert v-if="tasksError" type="error" :title="tasksError" class="gap" />
  <NSpin v-else-if="!tasksLoaded" class="gap" />
  <NEmpty v-else-if="list.length === 0" :description="current.empty" class="empty" />
  <div v-else class="list">
    <template v-for="u in folded.shown" :key="u.task.id">
      <TaskCard
        :task="u.task"
        :mobile="mobile"
        @open="(id) => setQuery({ task: String(id) })"
        @batch="(id) => setQuery({ batch: String(id) })"
      />
      <div v-if="u.members.length" class="members">
        <NButton text size="small" class="members-toggle" @click="toggleGroup(u.task.id)">
          {{ openGroups.has(u.task.id) ? '收起' : shownMembers(u).length < u.members.length ? '展开' : '' }}
          {{ u.members.length }} 个转码：{{ stateCounts(u.members) }}
        </NButton>
        <TaskCard
          v-for="m in shownMembers(u)"
          :key="m.id"
          :task="m"
          :mobile="mobile"
          @open="(id) => setQuery({ task: String(id) })"
          @batch="(id) => setQuery({ batch: String(id) })"
        />
      </div>
    </template>
  </div>

  <div v-if="tasksLoaded && view === 'active' && list.length > FOLDED_CARDS" class="more">
    <NButton text type="primary" @click="unfolded = !unfolded">
      {{ unfolded ? '收起' : `展开（共 ${list.length} 个）` }}
    </NButton>
    <div v-if="unfolded && folded.hidden > 0" class="more-note">另有 {{ folded.hidden }} 个排队任务未显示</div>
  </div>

  <div v-if="tasksLoaded && view === 'finished' && moreFinished" class="more">
    <NButton :loading="loadingMore" @click="more">加载更早的任务</NButton>
    <div v-if="moreError" class="more-error">{{ moreError }}</div>
  </div>

  <TaskDetail :id="openId" :mobile="mobile" @close="setQuery({ task: undefined })" />
</template>

<style scoped>
.count {
  margin-left: 6px;
  font-size: 12px;
  opacity: 0.7;
}
.filter {
  margin-top: 12px;
}
.gap {
  margin-top: 16px;
}
.empty {
  margin-top: 48px;
}
.list {
  display: flex;
  flex-direction: column;
  gap: 10px;
  margin-top: 12px;
}
.members {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin: -4px 0 0 16px;
  padding-left: 12px;
  border-left: 2px solid rgba(128, 128, 128, 0.25);
}
.members-toggle {
  align-self: flex-start;
  font-size: 13px;
}
.more {
  margin: 16px 0;
  text-align: center;
}
.more-note {
  margin-top: 6px;
  font-size: 13px;
  opacity: 0.7;
}
.more-error {
  margin-top: 6px;
  font-size: 13px;
  color: #d03050;
}
</style>
