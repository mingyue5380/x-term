<!--
  AiModelsSection — 设置 › AI › 模型：模型（provider）列表与激活模型。

  原为设置页「AI 助手」标签里的模型列表卡片。数据仍走 settings store
  （aiProviders / aiActive，随 settings.save() 持久化），改动即时生效；
  添加 / 编辑走弹窗表单。
-->
<script setup lang="ts">
import { reactive, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import type { FormInstance, FormRules } from "element-plus";
import HelpTip from "@/components/HelpTip.vue";
import { useSettingsStore } from "@/stores/settings";
import { errorMessage } from "@/utils/error";
import { ProviderKind, PROVIDER_DEFAULTS } from "@/api/types";
import type { ProviderConfig, ProviderKind as ProviderKindType } from "@/api/types";

const settings = useSettingsStore();

// 添加/编辑 provider 弹窗
const providerDialogVisible = ref(false);
const providerFormRef = ref<FormInstance>();
/** 编辑模式：正在编辑的 provider 下标；null 表示新增。 */
const editingIndex = ref<number | null>(null);
const providerForm = reactive<{
  kind: ProviderKindType;
  baseUrl: string;
  apiKey: string;
  model: string;
  maxOutput: number;
  contextWindow: number;
  maxToolCalls: number;
  temperature: number | null;
  connectTimeoutSecs: number;
  readTimeoutSecs: number;
  multimodal: boolean;
}>({
  kind: ProviderKind.OpenAi,
  baseUrl: defaultBaseUrl(ProviderKind.OpenAi),
  apiKey: "",
  model: "",
  maxOutput: PROVIDER_DEFAULTS.maxOutput,
  contextWindow: PROVIDER_DEFAULTS.contextWindow,
  maxToolCalls: PROVIDER_DEFAULTS.maxToolCalls,
  temperature: null,
  connectTimeoutSecs: PROVIDER_DEFAULTS.connectTimeoutSecs,
  readTimeoutSecs: PROVIDER_DEFAULTS.readTimeoutSecs,
  multimodal: false,
});

const providerRules: FormRules = {
  kind: [{ required: true, message: "请选择类型", trigger: "change" }],
  baseUrl: [{ required: false }],
  apiKey: [{ required: true, message: "请输入 API Key", trigger: "blur" }],
  model: [{ required: true, message: "请输入模型名", trigger: "blur" }],
  maxOutput: [
    { required: true, message: "请输入最大输出", trigger: "blur" },
    { type: "number", min: 1, max: 1000000, message: "1 ~ 1000000", trigger: "blur" },
  ],
  contextWindow: [
    { required: true, message: "请输入上下文大小", trigger: "blur" },
    { type: "number", min: 1, max: 10000000, message: "1 ~ 10000000", trigger: "blur" },
  ],
  maxToolCalls: [
    { required: true, message: "请输入工具调用数", trigger: "blur" },
    { type: "number", min: 1, max: 1000, message: "1 ~ 1000", trigger: "blur" },
  ],
  temperature: [
    { type: "number", min: 0, max: 2, message: "0 ~ 2（留空则不发送）", trigger: "blur" },
  ],
  connectTimeoutSecs: [
    { required: true, message: "请输入建连超时", trigger: "blur" },
    { type: "number", min: 1, max: 3600, message: "1 ~ 3600 秒", trigger: "blur" },
  ],
  readTimeoutSecs: [
    { required: true, message: "请输入读取超时", trigger: "blur" },
    { type: "number", min: 1, max: 3600, message: "1 ~ 3600 秒", trigger: "blur" },
  ],
};

// ProviderKind 选项
const providerKindOptions: { value: ProviderKindType; label: string }[] = [
  { value: ProviderKind.OpenAi, label: "OpenAI" },
  { value: ProviderKind.DeepSeek, label: "DeepSeek" },
  { value: ProviderKind.Zhipu, label: "智谱 (Zhipu)" },
  { value: ProviderKind.Ollama, label: "Ollama" },
  { value: ProviderKind.OpenAiCompatible, label: "OpenAI 兼容" },
];

function defaultBaseUrl(kind: ProviderKindType): string {
  switch (kind) {
    case ProviderKind.OpenAi:
      return "https://api.openai.com/v1";
    case ProviderKind.DeepSeek:
      return "https://api.deepseek.com/v1";
    case ProviderKind.Zhipu:
      return "https://open.bigmodel.cn/api/paas/v4";
    case ProviderKind.Ollama:
      return "http://localhost:11434/v1";
    case ProviderKind.OpenAiCompatible:
    default:
      return "";
  }
}

function kindLabel(kind: string): string {
  return providerKindOptions.find((o) => o.value === kind)?.label ?? kind;
}

// 当切换 provider 类型时，如果 baseUrl 为空或仍是上一个默认值，则自动填新默认值
function onProviderKindChange(kind: ProviderKindType) {
  const prev = providerForm.baseUrl;
  // 若为空，或是任一已知默认值（即用户未自定义），自动更新
  const allDefaults = new Set(providerKindOptions.map((o) => defaultBaseUrl(o.value)));
  if (!prev || allDefaults.has(prev)) {
    providerForm.baseUrl = defaultBaseUrl(kind);
  }
}

function openProviderDialog() {
  editingIndex.value = null;
  providerForm.kind = ProviderKind.OpenAi;
  providerForm.baseUrl = defaultBaseUrl(ProviderKind.OpenAi);
  providerForm.apiKey = "";
  providerForm.model = "";
  providerForm.maxOutput = PROVIDER_DEFAULTS.maxOutput;
  providerForm.contextWindow = PROVIDER_DEFAULTS.contextWindow;
  providerForm.maxToolCalls = PROVIDER_DEFAULTS.maxToolCalls;
  providerForm.temperature = null;
  providerForm.connectTimeoutSecs = PROVIDER_DEFAULTS.connectTimeoutSecs;
  providerForm.readTimeoutSecs = PROVIDER_DEFAULTS.readTimeoutSecs;
  providerForm.multimodal = false;
  providerDialogVisible.value = true;
}

/** 编辑已有 provider：回填表单（apiKey 为明文，方便修改）。 */
function openEditProvider(p: ProviderConfig, index: number) {
  editingIndex.value = index;
  providerForm.kind = p.kind;
  providerForm.baseUrl = p.baseUrl;
  providerForm.apiKey = p.apiKey;
  providerForm.model = p.model;
  providerForm.maxOutput = p.maxOutput ?? PROVIDER_DEFAULTS.maxOutput;
  providerForm.contextWindow = p.contextWindow ?? PROVIDER_DEFAULTS.contextWindow;
  providerForm.maxToolCalls = p.maxToolCalls ?? PROVIDER_DEFAULTS.maxToolCalls;
  providerForm.temperature = p.temperature ?? null;
  providerForm.connectTimeoutSecs = p.connectTimeoutSecs ?? PROVIDER_DEFAULTS.connectTimeoutSecs;
  providerForm.readTimeoutSecs = p.readTimeoutSecs ?? PROVIDER_DEFAULTS.readTimeoutSecs;
  providerForm.multimodal = p.multimodal ?? false;
  providerDialogVisible.value = true;
}

async function submitProvider() {
  if (!providerFormRef.value) return;
  try {
    await providerFormRef.value.validate();
  } catch {
    return;
  }
  const cfg: ProviderConfig = {
    kind: providerForm.kind,
    baseUrl: providerForm.baseUrl.trim(),
    apiKey: providerForm.apiKey.trim(),
    model: providerForm.model.trim(),
    maxOutput: providerForm.maxOutput,
    contextWindow: providerForm.contextWindow,
    maxToolCalls: providerForm.maxToolCalls,
    temperature: providerForm.temperature,
    connectTimeoutSecs: providerForm.connectTimeoutSecs,
    readTimeoutSecs: providerForm.readTimeoutSecs,
    multimodal: providerForm.multimodal,
  };
  if (editingIndex.value !== null) {
    // 编辑模式：按下标覆盖。
    const idx = editingIndex.value;
    const old = settings.aiProviders[idx];
    settings.aiProviders[idx] = cfg;
    // 激活项标识是 `${kind}:${model}`，若编辑后变了则同步更新。
    if (settings.aiActive === `${old.kind}:${old.model}`) {
      settings.aiActive = `${cfg.kind}:${cfg.model}`;
    }
  } else {
    // 新增模式：同 kind+model 视为重复，覆盖 apiKey/baseUrl 及参数
    const idx = settings.aiProviders.findIndex(
      (p) => p.kind === cfg.kind && p.model === cfg.model,
    );
    if (idx >= 0) {
      settings.aiProviders[idx] = cfg;
    } else {
      settings.aiProviders.push(cfg);
    }
    // 若尚无激活模型，自动设为激活
    if (!settings.aiActive) {
      settings.aiActive = `${cfg.kind}:${cfg.model}`;
    }
  }
  try {
    await settings.save();
    ElMessage.success(editingIndex.value !== null ? "已保存修改" : "已添加 provider");
    providerDialogVisible.value = false;
  } catch (e) {
    ElMessage.error("保存失败：" + errorMessage(e));
  }
}

async function removeProvider(p: ProviderConfig) {
  try {
    await ElMessageBox.confirm(
      `确定删除 ${kindLabel(p.kind)} / ${p.model} 吗？`,
      "删除确认",
      { type: "warning", confirmButtonText: "删除", cancelButtonText: "取消" },
    );
  } catch {
    return;
  }
  const key = `${p.kind}:${p.model}`;
  settings.aiProviders = settings.aiProviders.filter(
    (x) => !(x.kind === p.kind && x.model === p.model),
  );
  if (settings.aiActive === key) {
    settings.aiActive = settings.aiProviders.length
      ? `${settings.aiProviders[0].kind}:${settings.aiProviders[0].model}`
      : null;
  }
  try {
    await settings.save();
    ElMessage.success("已删除");
  } catch (e) {
    ElMessage.error("保存失败：" + errorMessage(e));
  }
}

async function setActive(p: ProviderConfig) {
  settings.aiActive = `${p.kind}:${p.model}`;
  try {
    await settings.save();
    ElMessage.success(`已设为默认模型：${kindLabel(p.kind)} / ${p.model}`);
  } catch (e) {
    ElMessage.error("保存失败：" + errorMessage(e));
  }
}
</script>

<template>
  <div class="ai-models-section">
    <div class="form-card no-pad">
      <div class="table-head">
        <div class="table-head-left">
          <span class="table-title">模型列表</span>
          <span class="table-warn-tip">
            <el-icon><WarningFilled /></el-icon>
            AI 数据会上传到所选模型服务，请勿输入敏感信息
          </span>
        </div>
        <el-button size="small" type="primary" plain :icon="'Plus'" @click="openProviderDialog">
          添加 Provider
        </el-button>
      </div>
      <el-table
        :data="settings.aiProviders"
        empty-text="尚未添加任何 provider"
        max-height="460"
      >
        <el-table-column label="模型" min-width="200">
          <template #default="{ row }">
            <span class="mono">{{ row.model }}</span>
            <el-tag v-if="row.multimodal" type="warning" size="small" effect="plain" class="mm-tag">
              多模态
            </el-tag>
          </template>
        </el-table-column>

        <el-table-column label="状态" width="90" align="center">
          <template #default="{ row }">
            <el-tag
              v-if="settings.aiActive === `${row.kind}:${row.model}`"
              type="success"
              size="small"
              effect="dark"
            >
              激活
            </el-tag>
            <span v-else class="muted">-</span>
          </template>
        </el-table-column>

        <el-table-column label="操作" width="240" align="center" fixed="right">
          <template #default="{ row, $index }">
            <el-button
              size="small"
              :type="settings.aiActive === `${row.kind}:${row.model}` ? 'success' : 'primary'"
              :disabled="settings.aiActive === `${row.kind}:${row.model}`"
              @click="setActive(row)"
            >
              {{ settings.aiActive === `${row.kind}:${row.model}` ? "已激活" : "设为激活" }}
            </el-button>
            <el-button size="small" @click="openEditProvider(row, $index)">
              编辑
            </el-button>
            <el-button size="small" type="danger" @click="removeProvider(row)">
              删除
            </el-button>
          </template>
        </el-table-column>
      </el-table>
    </div>

    <!-- 添加/编辑 Provider 弹窗 -->
    <el-dialog
      v-model="providerDialogVisible"
      :title="editingIndex !== null ? '编辑 Provider' : '添加 Provider'"
      width="620px"
      :close-on-click-modal="false"
    >
      <el-form
        ref="providerFormRef"
        :model="providerForm"
        :rules="providerRules"
        label-width="120px"
        label-position="right"
      >
        <el-form-item label="类型" prop="kind">
          <el-select
            v-model="providerForm.kind"
            style="width: 100%"
            @change="onProviderKindChange"
          >
            <el-option
              v-for="o in providerKindOptions"
              :key="o.value"
              :label="o.label"
              :value="o.value"
            />
          </el-select>
        </el-form-item>

        <el-form-item label="Base URL" prop="baseUrl">
          <el-input v-model="providerForm.baseUrl" placeholder="自动填充，可修改" />
        </el-form-item>

        <el-form-item label="API Key" prop="apiKey">
          <el-input v-model="providerForm.apiKey" type="password" show-password placeholder="sk-..." />
        </el-form-item>

        <el-form-item label="Model" prop="model">
          <el-input v-model="providerForm.model" placeholder="例如 gpt-4o-mini" />
        </el-form-item>

        <el-form-item label="多模态">
          <el-switch v-model="providerForm.multimodal" />
          <span class="muted form-hint">开启后终端助手 / 数据库助手可附带图片提问</span>
        </el-form-item>

        <el-divider content-position="left">模型参数</el-divider>

        <div class="provider-params-grid">
          <el-form-item prop="contextWindow">
            <template #label>
              <HelpTip content="tokens，超出部分的历史消息会被裁剪">上下文大小</HelpTip>
            </template>
            <el-input-number
              v-model="providerForm.contextWindow"
              :min="1"
              :max="10000000"
              :step="4096"
              :controls="false"
              style="width: 100%"
            />
          </el-form-item>

          <el-form-item prop="maxOutput">
            <template #label>
              <HelpTip content="tokens（请求体 max_tokens）">最大输出</HelpTip>
            </template>
            <el-input-number
              v-model="providerForm.maxOutput"
              :min="1"
              :max="1000000"
              :step="1024"
              :controls="false"
              style="width: 100%"
            />
          </el-form-item>

          <el-form-item prop="maxToolCalls">
            <template #label>
              <HelpTip content="智能体模式单次对话的最大工具调用数">工具调用数</HelpTip>
            </template>
            <el-input-number
              v-model="providerForm.maxToolCalls"
              :min="1"
              :max="1000"
              :controls="false"
              style="width: 100%"
            />
          </el-form-item>

          <el-form-item prop="temperature">
            <template #label>
              <HelpTip content="采样温度，留空表示不发送">温度</HelpTip>
            </template>
            <el-input-number
              v-model="providerForm.temperature"
              :min="0"
              :max="2"
              :step="0.1"
              :precision="1"
              :controls="false"
              placeholder="留空由服务端默认"
              style="width: 100%"
            />
          </el-form-item>

          <el-form-item prop="connectTimeoutSecs">
            <template #label>
              <HelpTip content="秒，DNS 解析/建连最长等待">建连超时</HelpTip>
            </template>
            <el-input-number
              v-model="providerForm.connectTimeoutSecs"
              :min="1"
              :max="3600"
              :controls="false"
              style="width: 100%"
            />
          </el-form-item>

          <el-form-item prop="readTimeoutSecs">
            <template #label>
              <HelpTip content="秒，流式响应间隔最长等待；长思考模型需调大">读取超时</HelpTip>
            </template>
            <el-input-number
              v-model="providerForm.readTimeoutSecs"
              :min="1"
              :max="3600"
              :controls="false"
              style="width: 100%"
            />
          </el-form-item>
        </div>
      </el-form>

      <template #footer>
        <el-button @click="providerDialogVisible = false">取消</el-button>
        <el-button type="primary" @click="submitProvider">
          {{ editingIndex !== null ? "保存修改" : "添加" }}
        </el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped lang="scss">
@use "../../styles/settings-form";

/* 表格卡片头部（标题 + 操作按钮） */
.table-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 14px 16px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
.table-title {
  font-size: 13px;
  font-weight: 600;
  letter-spacing: 0.5px;
  color: var(--el-text-color-primary);
}
/* 表头左侧：标题 + 内联提示 */
.table-head-left {
  display: flex;
  align-items: center;
  gap: 14px;
  min-width: 0;
}
/* 标题右侧的警示提示 */
.table-warn-tip {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 12px;
  font-weight: 400;
  letter-spacing: normal;
  color: var(--el-color-warning);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.table-warn-tip .el-icon {
  font-size: 14px;
  flex-shrink: 0;
}

/* 模型名：等宽字体 */
.mono {
  font-family: var(--app-font-mono);
  font-size: 13px;
  color: var(--el-text-color-regular);
}

/* 表单行内辅助说明（如多模态开关旁的解释文字）。 */
.form-hint {
  margin-left: 10px;
  font-size: 12px;
}

/* 模型列表中的「多模态」标签。 */
.mm-tag {
  margin-left: 6px;
}

/* Provider 弹窗：模型参数两列并排（上下文/最大输出、工具调用数/温度、建连超时/读取超时）。 */
.provider-params-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  column-gap: 16px;
}
.provider-params-grid :deep(.el-form-item) {
  margin-bottom: 14px;
}
.provider-params-grid :deep(.el-form-item__label) {
  white-space: nowrap;
  /* el-form-item__label 默认 align-items: flex-start，问号图标会被顶到顶部；
     改为 center 让图标与文字垂直居中对齐 */
  align-items: center;
}
/* el-tooltip 触发器 span 默认行高 32px 且图标基线对齐，会产生偏移；
   改成 inline-flex 后图标以自身高度居中 */
.provider-params-grid :deep(.el-tooltip__trigger) {
  display: inline-flex;
  align-items: center;
}
</style>
