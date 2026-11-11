<script setup lang="ts">
/**
 * 文档树的右键菜单与相关弹窗。
 *
 * 工作台（TreeBrowse）和阅读页左树（DocView）共用这一份，保证两边
 * 的菜单项、确认文案和校验规则完全一致。目录是虚拟节点，只有带
 * `path` 的真实目录才会有菜单；序号分组节点不响应右键。
 */
import { computed, ref } from 'vue'
import { useRouter } from 'vue-router'
import {
  NButton,
  NDropdown,
  NInput,
  NModal,
  NSelect,
  NSpace,
  useMessage,
  type DropdownOption,
  type TreeDragInfo,
  type TreeDropInfo,
  type TreeOption,
} from 'naive-ui'
import type { AssetMoveReport, DocListItem } from '@/api/types'
import { createDir, createDoc, deleteDir, deleteDoc, moveDoc, renameDir } from '@/api/projects'
import type { TreeNode } from '@/stores/project'
import { downloadExport } from '@/utils/download'
import { encodeDocPath } from '@/utils/markdown'

const props = defineProps<{
  slug: string
  branch: string
  docs: DocListItem[]
  canWrite: boolean
}>()

const emit = defineEmits<{ changed: [opts?: { revealDir?: string }] }>()
const router = useRouter()
const message = useMessage()

function assetSummary(a?: AssetMoveReport) {
  if (!a) return ''
  const n = a.moved + a.copied
  return n ? `（附件 ${n} 个）` : ''
}

function showAssetWarnings(a?: AssetMoveReport) {
  if (a?.warnings.length) message.warning(a.warnings[0])
}

// ---- drag to move ----
// 拖拽只负责「文档 → 目录」，落点后先弹确认框，确认后才提交移动。
// allowDrop 的入参没有 dragNode，只能在 dragstart 时记住拖拽源。
let dragSource: TreeNode | null = null

function dirOf(path: string) {
  const i = path.lastIndexOf('/')
  return i < 0 ? '' : path.slice(0, i)
}

function onDragStart({ node }: TreeDragInfo) {
  dragSource = node as unknown as TreeNode
}

function allowDrop(info: { node: TreeOption; dropPosition: string; phase?: string }): boolean {
  if (!props.canWrite) return false
  const target = info.node as unknown as TreeNode
  const dragged = dragSource
  if (!dragged?.isDoc || !dragged.doc) return false
  if (target.isDoc || target.path === undefined) return false
  if (info.dropPosition !== 'inside') return false
  // 拖回原目录没有意义，不给落点
  return dirOf(dragged.doc.path) !== target.path
}

const showMoveConfirm = ref(false)
const pendingMove = ref<{
  doc: DocListItem
  fromDir: string
  toDir: string
  newPath: string
} | null>(null)
const moving = ref(false)

function onDrop({ node, dragNode }: TreeDropInfo) {
  const target = node as unknown as TreeNode
  const dragged = dragNode as unknown as TreeNode
  const doc = dragged.doc
  if (!doc || target.isDoc || target.path === undefined) return
  const name = doc.path.split('/').pop() || doc.path
  const newPath = target.path ? `${target.path}/${name}` : name
  if (newPath === doc.path) return
  pendingMove.value = {
    doc,
    fromDir: dirOf(doc.path),
    toDir: target.path,
    newPath,
  }
  showMoveConfirm.value = true
}

async function submitMove() {
  const pending = pendingMove.value
  if (!pending) return
  moving.value = true
  try {
    const res = await moveDoc(props.slug, pending.doc.id, {
      new_path: pending.newPath,
      branch: props.branch,
    })
    message.success(`已移动到 ${pending.toDir || '根目录'}${assetSummary(res.assets)}`)
    showAssetWarnings(res.assets)
    showMoveConfirm.value = false
    emit('changed')
  } catch (e: unknown) {
    message.error((e as Error).message)
  } finally {
    moving.value = false
  }
}

function cancelMove() {
  showMoveConfirm.value = false
  // 取消时把树重新渲染回拖动前的结构（n-tree 不维护数据，靠 props）
  emit('changed')
}

// ---- context menu ----
const showMenu = ref(false)
const menuX = ref(0)
const menuY = ref(0)
const contextNode = ref<TreeNode | null>(null)

const contextDoc = computed(() =>
  contextNode.value?.isDoc ? contextNode.value.doc ?? null : null,
)
const contextDir = computed(() =>
  !contextNode.value?.isDoc ? (contextNode.value?.path ?? null) : null,
)

const menuOptions = computed<DropdownOption[]>(() => {
  if (contextDoc.value) {
    const opts: DropdownOption[] = [{ label: '查看', key: 'view' }]
    if (props.canWrite) {
      opts.push(
        { label: '编辑', key: 'edit' },
        { type: 'divider', key: 'd1' },
        { label: '重命名', key: 'rename' },
        { label: '删除', key: 'delete' },
        { type: 'divider', key: 'd2' },
      )
    }
    opts.push({ label: '导出 Markdown', key: 'export' })
    return opts
  }
  if (contextDir.value !== null) {
    if (!props.canWrite) return [{ label: '导出 ZIP', key: 'export-dir' }]
    return [
      { label: '在此新增文档', key: 'add-doc' },
      { label: '新增子目录', key: 'add-dir' },
      { type: 'divider', key: 'd1' },
      { label: '重命名目录', key: 'rename-dir' },
      { label: '删除目录', key: 'delete-dir' },
      { type: 'divider', key: 'd2' },
      { label: '导出 ZIP', key: 'export-dir' },
    ]
  }
  return []
})

function openMenu(e: MouseEvent, node: TreeNode) {
  // 序号分组之类的虚拟节点没有真实目录路径，不弹菜单
  if (!node.isDoc && !node.path) return
  e.preventDefault()
  e.stopPropagation()
  contextNode.value = node
  menuX.value = e.clientX
  menuY.value = e.clientY
  showMenu.value = true
}

function onContext(key: string) {
  showMenu.value = false
  const doc = contextDoc.value
  const dir = contextDir.value
  if (doc) {
    if (key === 'view') openDoc(doc.path)
    else if (key === 'edit') openDoc(doc.path, true)
    else if (key === 'rename') openRenameDoc(doc)
    else if (key === 'delete') void removeDoc(doc)
    else if (key === 'export') void exportDoc(doc)
    return
  }
  if (dir === null) return
  if (key === 'add-doc') openCreateDoc(dir)
  else if (key === 'add-dir') openCreateDir(dir)
  else if (key === 'rename-dir') openRenameDir(dir)
  else if (key === 'delete-dir') openDeleteDir(dir)
  else if (key === 'export-dir') void exportDir(dir)
}

function openDoc(path: string, edit = false) {
  router.push(`/p/${props.slug}/${edit ? 'edit' : 'view'}/${encodeDocPath(path)}`)
}

async function exportDoc(doc: DocListItem) {
  try {
    const q = props.branch ? `?branch=${encodeURIComponent(props.branch)}` : ''
    await downloadExport(
      `/api/projects/${props.slug}/docs/${doc.id}/export${q}`,
      doc.path.split('/').pop() || 'document.md',
    )
  } catch (e: unknown) {
    message.error((e as Error).message)
  }
}

async function exportDir(dir: string) {
  try {
    const qs = new URLSearchParams()
    if (props.branch) qs.set('branch', props.branch)
    qs.set('path', dir)
    await downloadExport(
      `/api/projects/${props.slug}/export/zip?${qs.toString()}`,
      `${props.slug}-${props.branch}-${dir.replace(/\//g, '-')}.zip`,
    )
  } catch (e: unknown) {
    message.error((e as Error).message)
  }
}

// ---- document actions ----
async function removeDoc(doc: DocListItem) {
  try {
    await deleteDoc(props.slug, doc.id, props.branch)
    message.success(`已删除 ${doc.path}`)
    emit('changed')
  } catch (e: unknown) {
    message.error((e as Error).message)
  }
}

const showRenameDoc = ref(false)
const renameDocTarget = ref<DocListItem | null>(null)
const renameDocValue = ref('')
const renameDocDir = ref('')

function openRenameDoc(doc: DocListItem) {
  renameDocTarget.value = doc
  const i = doc.path.lastIndexOf('/')
  renameDocDir.value = i < 0 ? '' : doc.path.slice(0, i)
  renameDocValue.value = i < 0 ? doc.path : doc.path.slice(i + 1)
  showRenameDoc.value = true
}

async function submitRenameDoc() {
  if (!renameDocTarget.value) return
  // 只改文件名：移动目录请直接把文档拖到目标目录（目录菜单里没有「移动」）
  const name = renameDocValue.value.trim().split('/').pop() || ''
  const np = renameDocDir.value ? `${renameDocDir.value}/${name}` : name
  if (!name || np === renameDocTarget.value.path) {
    showRenameDoc.value = false
    return
  }
  if (!/\.(md|markdown)$/i.test(name)) {
    message.warning('文件名需以 .md 结尾')
    return
  }
  const clash = nameConflicts(np, renameDocTarget.value.id)
  if (clash.length) {
    showDupDialog('rename', clash)
    return
  }
  try {
    await moveDoc(props.slug, renameDocTarget.value.id, {
      new_path: np,
      branch: props.branch,
    })
    message.success('已重命名')
    showRenameDoc.value = false
    emit('changed')
  } catch (e: unknown) {
    message.error((e as Error).message)
  }
}

// ---- directories ----
const showCreateDir = ref(false)
const createDirParent = ref('')
const createDirValue = ref('')
const creatingDir = ref(false)

function openCreateDir(parent = '') {
  createDirParent.value = parent
  createDirValue.value = parent ? `${parent}/` : ''
  showCreateDir.value = true
}

async function submitCreateDir() {
  const p = createDirValue.value.trim().replace(/\/+$/, '')
  if (!p) {
    message.warning('请输入目录路径')
    return
  }
  creatingDir.value = true
  try {
    await createDir(props.slug, { path: p })
    message.success(`已创建目录 ${p}`)
    showCreateDir.value = false
    emit('changed', { revealDir: p })
  } catch (e: unknown) {
    message.error((e as Error).message)
  } finally {
    creatingDir.value = false
  }
}

const showRenameDir = ref(false)
const renameDirOld = ref('')
const renameDirValue = ref('')

function openRenameDir(dir: string) {
  renameDirOld.value = dir
  renameDirValue.value = dir
  showRenameDir.value = true
}

async function submitRenameDir() {
  const np = renameDirValue.value.trim().replace(/\/+$/, '')
  if (!np || np === renameDirOld.value) {
    showRenameDir.value = false
    return
  }
  try {
    const res = await renameDir(props.slug, {
      path: renameDirOld.value,
      new_path: np,
      branch: props.branch,
    })
    message.success(`已重命名目录（移动 ${res.moved} 篇文档）${assetSummary(res.assets)}`)
    showAssetWarnings(res.assets)
    showRenameDir.value = false
    emit('changed')
  } catch (e: unknown) {
    message.error((e as Error).message)
  }
}

const showDeleteDir = ref(false)
const deleteDirPath = ref('')
const deleteDirDocs = ref<DocListItem[]>([])
const deletingDir = ref(false)

function openDeleteDir(dir: string) {
  deleteDirPath.value = dir
  const prefix = `${dir}/`
  deleteDirDocs.value = props.docs.filter((d) => d.path.startsWith(prefix))
  showDeleteDir.value = true
}

async function submitDeleteDir() {
  deletingDir.value = true
  try {
    const res = await deleteDir(props.slug, {
      path: deleteDirPath.value,
      branch: props.branch,
    })
    message.success(
      res.deleted
        ? `已删除目录及 ${res.deleted} 篇文档`
        : `已删除空目录 ${deleteDirPath.value}`,
    )
    showDeleteDir.value = false
    emit('changed')
  } catch (e: unknown) {
    message.error((e as Error).message)
  } finally {
    deletingDir.value = false
  }
}

// ---- create document ----
const showCreateDoc = ref(false)
const creatingDoc = ref(false)
const createForm = ref({ path: '', template: 'blank' })

const templates = [
  { label: '空白文档', value: 'blank' },
  { label: 'README 模板', value: 'readme' },
  { label: '技术设计模板', value: 'design' },
]

const templateContent: Record<string, string> = {
  blank: '# 新文档\n\n',
  readme: '# 项目名称\n\n## 简介\n\n## 快速开始\n\n## 目录\n\n',
  design:
    '# 设计：xxx\n\n## 背景\n\n## 目标\n\n## 方案\n\n### 架构\n\n### 数据模型\n\n## 风险\n\n',
}

function openCreateDoc(dir = '') {
  createForm.value = {
    path: dir ? `${dir}/` : '',
    template: 'blank',
  }
  showCreateDoc.value = true
}

async function submitCreateDoc() {
  const p = createForm.value.path.trim()
  if (!p) {
    message.warning('请输入文档路径')
    return
  }
  if (!/\.(md|markdown)$/i.test(p)) {
    message.warning('文档路径需以 .md 结尾')
    return
  }
  const clash = nameConflicts(p)
  if (clash.length) {
    showDupDialog('create', clash)
    return
  }
  creatingDoc.value = true
  try {
    const d = await createDoc(props.slug, {
      path: p,
      content: templateContent[createForm.value.template] ?? templateContent.blank,
      branch: props.branch,
    })
    message.success(`已创建 ${d.path}`)
    showCreateDoc.value = false
    emit('changed')
    openDoc(d.path, true)
  } catch (e: unknown) {
    message.error((e as Error).message)
  } finally {
    creatingDoc.value = false
  }
}

// ---- same-name detection ----
// 一个项目内文件名保持唯一：新建或重命名到已有路径 / 另一目录下的同名
// 文件时，先提示而不是直接提交（与后端 check_path_free 的规则一致）。
const dupDialog = ref(false)
const dupItems = ref<DocListItem[]>([])
const dupSource = ref<'create' | 'rename'>('create')

function nameConflicts(path: string, excludeId?: string) {
  const target = path.trim().replace(/^\.\//, '')
  if (!target) return []
  const name = target.split('/').pop() || target
  return props.docs.filter(
    (d) =>
      d.id !== excludeId &&
      (d.path === target || (d.path.split('/').pop() || d.path) === name),
  )
}

function showDupDialog(source: 'create' | 'rename', items: DocListItem[]) {
  dupSource.value = source
  dupItems.value = items
  dupDialog.value = true
}

function resumeAfterDup() {
  dupDialog.value = false
  if (dupSource.value === 'create') showCreateDoc.value = true
  else showRenameDoc.value = true
}

defineExpose({ openMenu, openCreateDoc, openCreateDir, onDragStart, allowDrop, onDrop })
</script>

<template>
  <n-dropdown
    trigger="manual"
    placement="bottom-start"
    :show="showMenu"
    :x="menuX"
    :y="menuY"
    :options="menuOptions"
    @select="onContext"
    @clickoutside="showMenu = false"
  />

  <n-modal
    v-model:show="showRenameDoc"
    preset="dialog"
    title="重命名文档"
    positive-text="确定"
    negative-text="取消"
    @positive-click="submitRenameDoc"
  >
    <n-space vertical style="margin-top: 8px">
      <n-input v-model:value="renameDocValue" placeholder="新的文件名，如 overview.md" />
      <div class="muted" style="font-size: 12px">
        保持当前目录不变（{{ renameDocDir || '根目录' }}）；移动到其他目录请直接拖拽。
        旧文件名会保留为别名，其他文档里的链接仍可点击。
      </div>
    </n-space>
  </n-modal>

  <n-modal
    v-model:show="showCreateDoc"
    preset="dialog"
    title="新建文档"
    positive-text="创建"
    negative-text="取消"
    :loading="creatingDoc"
    @positive-click="submitCreateDoc"
  >
    <n-space vertical style="margin-top: 8px">
      <n-input
        v-model:value="createForm.path"
        placeholder="路径，如 docs/arch/overview.md（需以 .md 结尾）"
      />
      <n-select v-model:value="createForm.template" :options="templates" />
    </n-space>
  </n-modal>

  <n-modal
    v-model:show="showCreateDir"
    preset="dialog"
    title="新建目录"
    positive-text="创建"
    negative-text="取消"
    :loading="creatingDir"
    @positive-click="submitCreateDir"
  >
    <n-space vertical style="margin-top: 8px">
      <n-input v-model:value="createDirValue" placeholder="目录路径，如 docs/architecture" />
      <div class="muted" style="font-size: 12px">
        目录会持久保存，即使里面还没有文档。
      </div>
    </n-space>
  </n-modal>

  <n-modal
    v-model:show="showRenameDir"
    preset="dialog"
    title="重命名目录"
    positive-text="确定"
    negative-text="取消"
    @positive-click="submitRenameDir"
  >
    <n-space vertical style="margin-top: 8px">
      <n-input v-model:value="renameDirValue" placeholder="新的目录路径" />
      <div class="muted" style="font-size: 12px; line-height: 1.7">
        目录下的文档会一起移动，其引用的本地图片也会跟着搬（共享附件只复制）；
        其他文档里指向这些文档的<b>相对链接</b>会按文件名或旧路径别名继续解析。
      </div>
    </n-space>
  </n-modal>

  <n-modal
    v-model:show="showDeleteDir"
    preset="dialog"
    type="warning"
    title="删除目录"
    positive-text="删除"
    negative-text="取消"
    :loading="deletingDir"
    @positive-click="submitDeleteDir"
  >
    <div style="font-size: 13px; line-height: 1.8">
      将删除目录
      <b class="mono">{{ deleteDirPath }}</b>
      及其所有子目录。
      <template v-if="deleteDirDocs.length">
        其中 <b>{{ deleteDirDocs.length }}</b> 篇文档会一起删除（提交为一个 commit）：
      </template>
      <template v-else>该目录当前没有文档。</template>
    </div>
    <div
      v-if="deleteDirDocs.length"
      class="card-surface"
      style="margin-top: 8px; max-height: 180px; overflow: auto"
    >
      <div
        v-for="(d, i) in deleteDirDocs"
        :key="d.id"
        class="row"
        style="padding: 6px 10px; font-size: 12.5px"
        :style="i % 2 ? 'background: var(--bg-soft)' : ''"
      >
        <span class="grow" style="word-break: break-all">{{ d.path }}</span>
      </div>
    </div>
  </n-modal>

  <n-modal
    v-model:show="showMoveConfirm"
    preset="dialog"
    title="移动文档"
    positive-text="移动"
    negative-text="取消"
    :loading="moving"
    @positive-click="submitMove"
    @negative-click="cancelMove"
    @close="cancelMove"
  >
    <div v-if="pendingMove" style="font-size: 13px; line-height: 1.9">
      将把 <b class="mono">{{ pendingMove.doc.path }}</b> 从
      <b class="mono">{{ pendingMove.fromDir || '根目录' }}</b> 移动到
      <b class="mono">{{ pendingMove.toDir || '根目录' }}</b>。<br />
      文件名保持不变；其引用的本地图片会一起搬到新目录（被其他文档共享的会复制一份）。<br />
      其他文档里指向它的链接会按旧路径别名继续解析，旧书签同样会跳转到新位置。
    </div>
  </n-modal>

  <n-modal
    v-model:show="dupDialog"
    preset="dialog"
    type="warning"
    title="已存在同名文档"
    positive-text="知道了"
    @positive-click="resumeAfterDup"
  >
    <div style="font-size: 13px; line-height: 1.8">
      项目内已有 {{ dupItems.length }} 篇同名文档（路径相同或文件名相同），为避免同名重复，请换一个名称后再提交：
    </div>
    <div class="card-surface" style="margin-top: 8px; max-height: 200px; overflow: auto">
      <div
        v-for="(d, i) in dupItems"
        :key="d.id"
        class="row"
        style="padding: 6px 10px; font-size: 13px"
        :style="i % 2 ? 'background: var(--bg-soft)' : ''"
      >
        <span class="grow" style="word-break: break-all">{{ d.path }}</span>
        <n-button size="tiny" quaternary type="primary" @click="openDoc(d.path)">查看</n-button>
      </div>
    </div>
  </n-modal>
</template>
