<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { listen } from "@tauri-apps/api/event";
import { api, errorMessage } from "./api";
import type { AppStatus, Model, ModelStatus, Target, ThemeChoice } from "./types";

const THEME_KEY = "solstice-theme";
const THEMES: ReadonlyArray<{ value: ThemeChoice; label: string }> = [
  { value: "system", label: "系统" },
  { value: "light", label: "浅色" },
  { value: "dark", label: "深色" },
];
// Show the recommended/default target first in the selector.
const TARGETS: readonly Target[] = ["dsh", "workbuddy"];

const EMPTY_STATUS: AppStatus = {
  phase: "starting",
  message: "正在启动 Solstice 模型服务",
  endpoint: "http://127.0.0.1:41980/v1",
  opencode_version: null,
  runtime_path: null,
  models: [],
  available_models: [],
  excluded_models: [],
  target: "dsh",
  models_file: null,
  dsh_home: "",
  dsh_profiles: [],
  probe_running: false,
  use_system_proxy: false,
  sync_message: null,
  native_rejections: 0,
  last_native_tool: null,
  last_permission_error: null,
  last_handoff_status: null,
  last_event_type: null,
  active_sessions: 0,
  retry_state: null,
  last_event_error: null,
  last_event_at: null,
  updated_at: "",
};

function readTheme(): ThemeChoice {
  try {
    const saved = localStorage.getItem(THEME_KEY);
    if (saved === "system" || saved === "light" || saved === "dark") return saved;
  } catch {
    // localStorage may be unavailable in a locked-down webview.
  }
  return "system";
}

const status = ref<AppStatus>({ ...EMPTY_STATUS });
const theme = ref<ThemeChoice>(readTheme());
const selectedModelId = ref<string | null>(null);
const busy = ref<string | null>(null);
const feedback = ref<{ text: string; error: boolean } | null>(null);
const modelsFileDraft = ref("");
const forwardSecret = ref("");
const secretVisible = ref(false);
const secretCopied = ref(false);

const controlsBusy = computed(
  () => busy.value !== null || status.value.probe_running || status.value.phase !== "ready",
);
const selectedCount = computed(
  () =>
    status.value.available_models.filter((id) => !status.value.excluded_models.includes(id))
      .length,
);
const pendingCount = computed(
  () =>
    status.value.models.filter(
      (model) =>
        !status.value.available_models.includes(model.id) && model.status !== "unavailable",
    ).length,
);
const sortedModels = computed(() =>
  [...status.value.models].sort(
    (left, right) =>
      rank(left, status.value) - rank(right, status.value) ||
      left.name.localeCompare(right.name, "zh-CN"),
  ),
);
const dshProfilesPath = computed(() =>
  status.value.dsh_profiles.length
    ? `${status.value.dsh_home}/profiles/{${status.value.dsh_profiles.join(", ")}}/cordis.patch.yml`
    : "未检测到 DSH profile；请先启动一次 DeepSeek Harness",
);
const writeLabel = computed(() => `↓ 写入${targetName(status.value.target)}`);
const serviceState = computed(() => {
  if (status.value.phase === "error") return "error";
  if (status.value.phase === "stopped") return "stopped";
  if (status.value.probe_running || busy.value !== null) return "busy";
  return "";
});

function targetName(target: Target): string {
  return target === "dsh" ? "DSH" : "WorkBuddy";
}

function statusFor(model: Model, current: AppStatus): ModelStatus {
  if (current.available_models.includes(model.id)) {
    return model.chat_only || model.status === "chat_only" ? "chat_only" : "available";
  }
  return model.status;
}

const FAILURE_LABELS: Record<string, string> = {
  timeout: "检测超时",
  quota: "额度不足",
  rate_limit: "请求受限",
  access: "访问受限",
};

function statusText(model: Model): string {
  const value = statusFor(model, status.value);
  if (value === "available") return "可用";
  if (value === "chat_only") return "可用 · 仅对话";
  if (value === "checking") return "检测中";
  if (value === "unavailable") {
    return (model.category && FAILURE_LABELS[model.category]) || "不可用";
  }
  return "待检测";
}

function statusClass(model: Model): string {
  const value = statusFor(model, status.value);
  if (value === "available") return "available";
  if (value === "chat_only") return "chat-only";
  if (value === "checking") return "checking";
  if (value === "unavailable") return "unavailable";
  return "waiting";
}

function rank(model: Model, current: AppStatus): number {
  if (current.available_models.includes(model.id)) return 0;
  if (model.status === "unavailable") return 2;
  return 1;
}

function isAvailable(model: Model): boolean {
  return status.value.available_models.includes(model.id);
}

function isChecked(model: Model): boolean {
  return isAvailable(model) && !status.value.excluded_models.includes(model.id);
}

function formatTokens(value: number | null): string {
  return value === null ? "未声明" : value.toLocaleString("zh-CN");
}

function formatTime(value: string | null): string {
  if (!value) return "尚未更新";
  if (value.startsWith("unix:")) {
    const seconds = Number(value.slice(5));
    if (Number.isFinite(seconds)) {
      return new Date(seconds * 1000).toLocaleString("zh-CN");
    }
  }
  return value;
}

function detailId(model: Model): string {
  return `model-detail-${model.id.replace(/[^a-zA-Z0-9_-]/g, "-")}`;
}

function toggleDetails(modelId: string): void {
  selectedModelId.value = selectedModelId.value === modelId ? null : modelId;
}

function onRowClick(model: Model, event: MouseEvent): void {
  const target = event.target as HTMLElement | null;
  if (target?.closest("button, input")) return;
  toggleDetails(model.id);
}

function onSelectionChange(model: Model, event: Event): void {
  const input = event.target as HTMLInputElement;
  void toggleSelection(model, input.checked);
}

function onProxyChange(event: Event): void {
  const input = event.target as HTMLInputElement;
  void toggleProxy(input.checked);
}

function applyTheme(): void {
  const media = window.matchMedia("(prefers-color-scheme: dark)");
  const resolved = theme.value === "system" ? (media.matches ? "dark" : "light") : theme.value;
  document.documentElement.dataset.theme = resolved;
  try {
    localStorage.setItem(THEME_KEY, theme.value);
  } catch {
    // Theme still applies for this session.
  }
}

function onSystemThemeChange(): void {
  if (theme.value === "system") applyTheme();
}

watch(theme, applyTheme, { immediate: true });
watch(
  () => status.value.models_file,
  (value) => {
    if (!modelsFileDraft.value && value) modelsFileDraft.value = value;
  },
  { immediate: true },
);
watch(
  () => status.value.models,
  (models) => {
    if (
      selectedModelId.value &&
      !models.some((model) => model.id === selectedModelId.value)
    ) {
      selectedModelId.value = null;
    }
  },
);

async function refresh(): Promise<void> {
  busy.value = "refresh";
  feedback.value = null;
  try {
    status.value = await api.refreshModels();
    feedback.value = { text: "免费模型目录已更新。", error: false };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function probe(): Promise<void> {
  busy.value = "probe";
  feedback.value = null;
  try {
    status.value = await api.probeModels();
    feedback.value = {
      text: "检测动作已完成；真实 OpenCode 体检尚未接入迁移版。",
      error: false,
    };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function importCurrent(): Promise<void> {
  busy.value = "import";
  feedback.value = null;
  try {
    const result = await api.importModels(
      status.value.target === "workbuddy" ? modelsFileDraft.value.trim() || null : null,
    );
    status.value = await api.getState();
    const profileNote =
      result.profiles !== undefined ? `，涉及 ${result.profiles} 个 profile` : "";
    feedback.value = {
      text: result.changed
        ? `已将 ${result.count} 个模型写入 ${result.target}${profileNote}。`
        : `${result.target} 配置已是最新，共 ${result.count} 个模型。`,
      error: false,
    };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function switchTarget(target: Target): Promise<void> {
  if (target === status.value.target || controlsBusy.value) return;
  busy.value = "target";
  feedback.value = null;
  try {
    status.value = await api.setTarget(target);
    try {
      const result = await api.importModels(
        target === "workbuddy" ? modelsFileDraft.value.trim() || null : null,
      );
      status.value = await api.getState();
      feedback.value = {
        text: result.changed
          ? `已切换到 ${targetName(target)}，写入 ${result.count} 个模型。`
          : `已切换到 ${targetName(target)}，配置已是最新。`,
        error: false,
      };
    } catch (error) {
      feedback.value = {
        text: `已切换到 ${targetName(target)}，但写入失败：${errorMessage(error)}`,
        error: true,
      };
    }
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function toggleSelection(model: Model, selected: boolean): Promise<void> {
  busy.value = "selection";
  feedback.value = null;
  try {
    status.value = await api.selectModel(model.id, selected);
    feedback.value = { text: "选择已保存，点击写入目标后生效。", error: false };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function reprobe(model: Model): Promise<void> {
  busy.value = "reprobe";
  feedback.value = null;
  try {
    const next = await api.probeModels(model.id);
    status.value = next;
    const result = next.models.find((item) => item.id === model.id);
    const resultText = result
      ? statusText(result)
      : "未返回模型结果";
    feedback.value = {
      text: `已完成重测 ${model.name}：${resultText}${result?.timing ? `（${result.timing}）` : ""}`,
      error: result?.status === "unavailable",
    };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function toggleProxy(enabled: boolean): Promise<void> {
  busy.value = "proxy";
  feedback.value = null;
  try {
    status.value = await api.setSystemProxy(enabled);
    feedback.value = { text: "系统代理设置已保存。", error: false };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

async function loadForwardSecret(): Promise<void> {
  try {
    forwardSecret.value = await api.getForwardSecret();
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  }
}

async function copyForwardSecret(): Promise<void> {
  if (!forwardSecret.value) await loadForwardSecret();
  if (!forwardSecret.value) return;
  try {
    await navigator.clipboard.writeText(forwardSecret.value);
    secretCopied.value = true;
    window.setTimeout(() => (secretCopied.value = false), 1600);
  } catch (error) {
    feedback.value = { text: `复制 SK 失败：${errorMessage(error)}`, error: true };
  }
}

async function restart(): Promise<void> {
  busy.value = "restart";
  feedback.value = null;
  try {
    status.value = await api.restartService();
    feedback.value = { text: "已重新启动隔离 OpenCode 服务。", error: false };
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  } finally {
    busy.value = null;
  }
}

let unlistenState: (() => void) | undefined;
let unlistenTray: (() => void) | undefined;
let disposed = false;
let mediaQuery: MediaQueryList | null = null;

onMounted(async () => {
  mediaQuery = window.matchMedia("(prefers-color-scheme: dark)");
  mediaQuery.addEventListener("change", onSystemThemeChange);

  // Register listeners before the initial state request so the runtime-ready
  // event cannot race past the Vue component during startup.
  try {
    const disposeState = await listen<AppStatus>("state-updated", (event) => {
      status.value = event.payload;
    });
    if (disposed) disposeState();
    else unlistenState = disposeState;

    const disposeTray = await listen<string>("tray-action", (event) => {
      if (event.payload === "refresh") void refresh();
      if (event.payload === "probe") void probe();
    });
    if (disposed) disposeTray();
    else unlistenTray = disposeTray;

    const next = await api.getState();
    status.value = next;
    void loadForwardSecret();
    // Do not call refresh while the runtime is starting. The backend startup
    // The runtime publishes the real model list after the v1 health and provider checks complete.
    if (next.phase === "ready" && next.models.length === 0) {
      status.value = await api.refreshModels();
    }
  } catch (error) {
    feedback.value = { text: errorMessage(error), error: true };
  }
});

onBeforeUnmount(() => {
  disposed = true;
  unlistenState?.();
  unlistenTray?.();
  mediaQuery?.removeEventListener("change", onSystemThemeChange);
  mediaQuery = null;
});
</script>

<template>
  <div class="app-shell">
    <header class="app-toolbar">
      <div class="brand">
        <span class="brand-mark" aria-hidden="true">S</span>
        <h1>Solstice</h1>
        <span class="toolbar-divider" aria-hidden="true"></span>
        <span class="surface-title">模型与服务</span>
      </div>
      <div class="toolbar-controls">
        <div class="theme-control" role="group" aria-label="界面主题">
          <button
            v-for="item in THEMES"
            :key="item.value"
            type="button"
            :class="{ active: theme === item.value }"
            :aria-pressed="theme === item.value ? 'true' : 'false'"
            @click="theme = item.value"
          >
            {{ item.label }}
          </button>
        </div>
        <span class="toolbar-divider" aria-hidden="true"></span>
        <label class="proxy-control">
          <span>使用系统代理</span>
          <input
            type="checkbox"
            role="switch"
            aria-label="使用系统代理"
            :checked="status.use_system_proxy"
            :disabled="controlsBusy || !['ready', 'error'].includes(status.phase)"
            @change="onProxyChange"
          />
        </label>
      </div>
    </header>

    <main class="workspace">
      <section class="command-bar" aria-label="模型操作">
        <div class="refresh-group">
          <h2>免费模型</h2>
          <div class="scan-actions" role="group" aria-label="读取与检测模型">
            <button type="button" :disabled="controlsBusy" @click="refresh">
              <span aria-hidden="true">↻</span>
              {{ busy === "refresh" ? "正在读取…" : "读取免费模型" }}
            </button>
            <button type="button" :disabled="controlsBusy" @click="probe">
              <span aria-hidden="true">⌁</span>
              {{ busy === "probe" ? "正在检测…" : "检测全部" }}
            </button>
          </div>
        </div>

        <div class="import-group">
          <div class="import-target">
            <div class="target-head">
              <span class="target-label">写入目标</span>
              <div class="target-switch" role="group" aria-label="写入目标">
                <button
                  v-for="target in TARGETS"
                  :key="target"
                  type="button"
                  :class="{ active: status.target === target }"
                  :aria-pressed="status.target === target ? 'true' : 'false'"
                  :disabled="controlsBusy"
                  @click="switchTarget(target)"
                >
                  {{ targetName(target) }}
                </button>
              </div>
            </div>
            <input
              v-if="status.target === 'workbuddy'"
              v-model="modelsFileDraft"
              class="file-path-input"
              placeholder="WorkBuddy models.json 路径"
              aria-label="WorkBuddy models.json 路径"
              spellcheck="false"
            />
            <p v-else class="file-path">{{ dshProfilesPath }}</p>
            <span class="selection-count">已选 {{ selectedCount }} 个可用模型</span>
          </div>
          <button class="primary" type="button" :disabled="controlsBusy" @click="importCurrent">
            {{ busy === "import" ? "正在写入…" : writeLabel }}
          </button>
        </div>
      </section>

      <section class="model-section" aria-labelledby="models-heading">
        <div class="list-toolbar">
          <div class="list-title">
            <h3 id="models-heading">模型清单</h3>
            <p class="table-hint">勾选决定写入，点击行查看详情。</p>
          </div>
          <dl class="metrics" aria-label="模型统计">
            <div>
              <dt>已发现</dt>
              <dd>{{ status.models.length }}</dd>
            </div>
            <div class="available-metric">
              <dt>可用</dt>
              <dd>{{ status.available_models.length }}</dd>
            </div>
            <div>
              <dt>待检测</dt>
              <dd>{{ pendingCount }}</dd>
            </div>
          </dl>
        </div>

        <div
          v-if="feedback"
          :class="feedback.error ? 'feedback error' : 'feedback'"
          :role="feedback.error ? 'alert' : 'status'"
          aria-live="polite"
        >
          {{ feedback.text }}
        </div>

        <div
          class="table-scroll"
          tabindex="0"
          role="region"
          aria-label="可滚动的模型清单"
        >
          <table class="model-table">
            <colgroup>
              <col class="check-column" />
              <col class="name-column" />
              <col class="capability-column" />
              <col class="status-column" />
              <col class="timing-column" />
            </colgroup>
            <thead>
              <tr>
                <th scope="col" aria-label="是否写入"></th>
                <th scope="col">模型</th>
                <th scope="col">能力</th>
                <th scope="col">状态</th>
                <th scope="col">耗时</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="sortedModels.length === 0">
                <td colspan="5">
                  <div class="empty-state">
                    <strong>
                      {{
                        status.phase === "error"
                          ? "模型服务暂不可用"
                          : status.phase === "ready"
                            ? "未发现免费模型"
                            : "正在读取免费模型"
                      }}
                    </strong>
                    <p>
                      {{
                        status.phase === "error"
                          ? "请查看底部状态，点击重试重新启动。"
                          : status.phase === "ready"
                            ? "点击读取免费模型，重新读取模型目录。"
                            : "正在安装或扫描模型，完成后将在这里显示。"
                      }}
                    </p>
                  </div>
                </td>
              </tr>
              <template v-for="model in sortedModels" :key="model.id">
                <tr
                  :class="selectedModelId === model.id ? 'model-row selected' : 'model-row'"
                  @click="onRowClick(model, $event)"
                >
                  <td class="check-cell">
                    <input
                      class="model-check"
                      type="checkbox"
                      :checked="isChecked(model)"
                      :disabled="controlsBusy || !isAvailable(model)"
                      :aria-label="`选择 ${model.name}`"
                      @click.stop
                      @change="onSelectionChange(model, $event)"
                    />
                  </td>
                  <td class="name-cell">
                    <button
                      type="button"
                      class="model-details"
                      :aria-expanded="selectedModelId === model.id ? 'true' : 'false'"
                      :aria-controls="
                        selectedModelId === model.id ? detailId(model) : undefined
                      "
                      @click.stop="toggleDetails(model.id)"
                    >
                      <span
                        :class="selectedModelId === model.id ? 'disclosure open' : 'disclosure'"
                      >
                        ›
                      </span>
                      <span class="model-name">Solstice · {{ model.name }}</span>
                    </button>
                  </td>
                  <td class="capability-cell">
                    <span v-if="model.reasoning" class="capability">推理</span>
                    <span v-if="model.images" class="capability">图片</span>
                    <span v-if="!model.reasoning && !model.images" class="capability-empty">
                      —
                    </span>
                  </td>
                  <td class="status-cell">
                    <span :class="['model-status', statusClass(model)]">
                      <span class="status-dot" aria-hidden="true"></span>
                      {{ statusText(model) }}
                    </span>
                  </td>
                  <td class="timing-cell">
                    {{ model.timing ?? (statusFor(model, status) === "pending" ? "尚未检测" : "响应耗时 —") }}
                  </td>
                </tr>
                <tr v-if="selectedModelId === model.id" class="model-detail-row">
                  <td colspan="5">
                    <div
                      :id="detailId(model)"
                      class="model-detail"
                      role="region"
                      :aria-label="`${model.name} 详情`"
                    >
                      <div class="detail-header">
                        <span>模型 ID</span>
                        <code>{{ model.id }}</code>
                      </div>
                      <div class="detail-specs">
                        <p>图片输入：{{ model.images ? "支持" : "不支持" }}</p>
                        <p>
                          上下文：{{ formatTokens(model.context) }} · 输入上限：
                          {{ formatTokens(model.input) }} · 输出上限：
                          {{ formatTokens(model.output) }}
                        </p>
                        <p>推理：{{ model.reasoning ? "支持" : "OpenCode 未声明支持" }}</p>
                      </div>
                      <div class="detail-events">
                        <p v-if="model.chat_only">
                          已自动关闭工具调用；写入后仅支持普通对话。
                        </p>
                        <p v-if="!model.toolcall" class="warning-text">
                          目录未声明工具能力。
                        </p>
                        <p>最近更新：{{ formatTime(status.updated_at) }}</p>
                      </div>
                      <div class="detail-actions">
                        <button
                          type="button"
                          :disabled="controlsBusy"
                          @click="reprobe(model)"
                        >
                          {{ busy === "reprobe" ? "正在检测…" : "重测" }}
                        </button>
                      </div>
                    </div>
                  </td>
                </tr>
              </template>
            </tbody>
          </table>
        </div>
      </section>

      <footer
        v-if="status.native_rejections > 0 || status.last_handoff_status"
        class="workspace-footer"
      >
        <p v-if="status.native_rejections > 0" class="rejection-note" role="status" aria-live="polite">
          已拒绝本机动作 {{ status.native_rejections }} 次
        </p>
        <p v-if="status.last_handoff_status" class="handoff-note" role="status" aria-live="polite">
          {{ status.last_handoff_status }}
        </p>
      </footer>

    </main>

    <section :class="['service-status', serviceState]" aria-label="服务状态">
      <div class="service-main">
        <span :class="['dot', serviceState]" aria-hidden="true"></span>
        <span role="status" aria-live="polite">{{ status.message }}</span>
        <span v-if="status.runtime_path" class="runtime-path">
          · runtime <code>{{ status.runtime_path }}</code>
        </span>
        <span v-if="status.probe_running" class="probe-progress">检测进行中</span>
        <button
          v-if="status.phase === 'error'"
          type="button"
          :disabled="busy !== null"
          @click="restart"
        >
          重试
        </button>
      </div>
      <div class="service-facts">
        <span>
          转发口 <code>{{ status.endpoint || "尚未启动" }}</code>
          <span class="secret-inline">
            · SK:
            <code>{{ secretVisible ? (forwardSecret || "读取中…") : "********" }}</code>
            <button type="button" class="secret-button" @click="secretVisible = !secretVisible">
              {{ secretVisible ? "隐藏" : "显示" }}
            </button>
            <button type="button" class="secret-button" @click="copyForwardSecret">
              {{ secretCopied ? "已复制" : "复制" }}
            </button>
          </span>
        </span>
        <span>
          OpenCode <code>{{ status.opencode_version ?? "—" }}</code>
        </span>
      </div>
    </section>
  </div>
</template>
