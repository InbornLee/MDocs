<script setup lang="ts">
import { computed, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { NButton, NSpin, NTag, NTree, type TreeOption } from 'naive-ui'
import { useProjectStore, type TreeNode } from '@/stores/project'
import { encodeDocPath } from '@/utils/markdown'
import { renderTreeLabel } from '@/utils/treeLabel'
import DocTreeMenus from '@/components/DocTreeMenus.vue'

const route = useRoute()
const router = useRouter()
const store = useProjectStore()
const slug = computed(() => route.params.slug as string)

const expandedKeys = ref<string[]>([])
const selectedKeys = ref<string[]>([])

const treeData = computed(() => store.tree as unknown as TreeOption[])

const defaultExpanded = computed(() => {
  // 展开所有带子节点的顶层节点（父节点可能是文档本身，不再只是目录）
  return store.tree.filter((n) => n.children?.length).map((n) => n.key)
})

function ensureExpanded() {
  if (expandedKeys.value.length === 0) expandedKeys.value = defaultExpanded.value
}
ensureExpanded()

const actions = ref<InstanceType<typeof DocTreeMenus> | null>(null)

function nodeProps({ option }: { option: TreeOption }) {
  const node = option as unknown as TreeNode
  return {
    onClick(e: MouseEvent) {
      // block-line 模式下 naive-ui 会把 nodeProps 合并到节点行上，同时
      // handleNodeClick 末尾又回调一次 nodeProps.onClick：同一个事件会进来
      // 两次，目录展开/收起会互相抵消。在这里去重，只处理第一次。
      const ev = e as MouseEvent & { __treeClickHandled?: boolean }
      if (ev.__treeClickHandled) return
      ev.__treeClickHandled = true
      // 点在展开箭头上时交给 n-tree 自己处理：否则这里会再切一次，
      // 目录看起来「点了没反应」，父节点是文档时还会顺带跳转
      if ((e.target as HTMLElement | null)?.closest('.n-tree-node-switcher')) return
      if (node.isDoc && node.doc) {
        router.push(`/p/${slug.value}/view/${encodeDocPath(node.doc.path)}`)
      } else if (!node.isDoc) {
        if (expandedKeys.value.includes(node.key)) {
          expandedKeys.value = expandedKeys.value.filter((k) => k !== node.key)
        } else {
          expandedKeys.value = [...expandedKeys.value, node.key]
        }
      }
    },
    onContextmenu(e: MouseEvent) {
      actions.value?.openMenu(e, node)
    },
  }
}

async function reload(opts?: { revealDir?: string }) {
  await store.loadDocs()
  if (!opts?.revealDir) return
  // 新建目录后自动展开它所在的所有层级，否则新节点藏在折叠的父目录里
  const parts = opts.revealDir.split('/')
  const keys = parts.map((_, i) => `dir:${parts.slice(0, i + 1).join('/')}`)
  expandedKeys.value = [...new Set([...expandedKeys.value, ...keys])]
}
</script>

<template>
  <div class="page">
    <div class="row-between wrap" style="margin-bottom: 14px">
      <div class="row">
        <span class="section-title" style="margin: 0">文档树</span>
        <n-tag size="small" :bordered="false">
          分支 {{ store.branchName }} · {{ store.docs.length }} 篇
        </n-tag>
        <span v-if="store.canWrite" class="muted" style="font-size: 12px">
          拖拽文档到目录可移动
        </span>
      </div>
      <div v-if="store.canWrite" class="row" style="gap: 8px">
        <n-button size="small" @click="actions?.openCreateDir()">新建目录</n-button>
        <n-button type="primary" size="small" @click="actions?.openCreateDoc()">新建文档</n-button>
      </div>
    </div>

    <n-spin :show="store.docsLoading">
      <div
        v-if="!store.docsLoading && store.docs.length === 0 && store.dirs.length === 0"
        class="empty-state"
      >
        此分支暂无文档或目录
        <div v-if="store.canWrite" style="margin-top: 12px">
          <n-button size="small" type="primary" @click="actions?.openCreateDoc()">
            创建第一篇文档
          </n-button>
        </div>
      </div>

      <n-tree
        v-else
        v-model:expanded-keys="expandedKeys"
        v-model:selected-keys="selectedKeys"
        :data="treeData"
        :node-props="nodeProps"
        :render-label="renderTreeLabel"
        block-line
        selectable
        draggable
        :allow-drop="(info) => actions?.allowDrop(info) ?? false"
        @dragstart="actions?.onDragStart"
        @drop="actions?.onDrop"
        :default-expanded-keys="defaultExpanded"
      />
    </n-spin>

    <DocTreeMenus
      ref="actions"
      :slug="slug"
      :branch="store.branchName"
      :docs="store.docs"
      :can-write="store.canWrite"
      @changed="reload"
    />
  </div>
</template>
