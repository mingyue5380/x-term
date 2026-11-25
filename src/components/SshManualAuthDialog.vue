<script setup lang="ts">
/**
 * SSH 认证失败后的手动认证弹窗。
 *
 * 连接失败为认证类错误（密码错误 / 服务器要求口令码等二次认证）时，terminals
 * store 置 `manualAuth` 状态，本组件弹出收集用户手动输入的密码 / 验证码，
 * 通过 `connect_session_with_manual_auth` 重试连接。
 *
 * - 密码留空时后端回退使用会话配置已保存的凭据；
 * - 口令码 / 验证码（OTP）会预填进 keyboard-interactive 首个验证码提示，其余
 *   提示仍会走 `ssh:auth_challenge` 弹窗；
 * - 重试仍为认证类错误时弹窗保持打开并展示错误，供用户继续尝试；
 * - 保险库解锁时提供 TOTP 下拉，选中后实时取码填入验证码框；
 * - 「保存并连接」在连接成功后把输入的密码写入会话凭据（认证方式改为密码），
 *   下次连接无需再手动输入。
 */
import { computed, ref, watch } from "vue";
import { ElMessage } from "element-plus";
import { useTerminalsStore } from "@/stores/terminals";
import { useSessionsStore } from "@/stores/sessions";
import { totpGenerate, totpList, type TotpEntry } from "@/api/totp";
import { credentialDelete, credentialSave } from "@/api/vault";
import { AuthType, type Session } from "@/api/types";

const terminals = useTerminalsStore();
const sessionsStore = useSessionsStore();

const password = ref("");
const otp = ref("");
/** 可用的 TOTP 条目（保险库未解锁时为空数组，隐藏下拉）。 */
const totpEntries = ref<TotpEntry[]>([]);

const current = computed(() => terminals.manualAuth);
const visible = computed(() => current.value !== null);

// 每次弹窗打开时清空输入并加载 TOTP 条目（加载失败静默隐藏该功能）。
watch(visible, async (v) => {
  if (v) {
    password.value = "";
    otp.value = "";
    try {
      totpEntries.value = await totpList();
    } catch {
      totpEntries.value = [];
    }
  }
});

/** 提交：调用 store 重试；成功/失败状态由 store 维护，弹窗随之关闭或保持。 */
async function submit() {
  const req = current.value;
  if (!req || req.busy) return;
  await terminals.retryWithManualAuth(password.value, otp.value);
}

/** 「保存并连接」是否可用：没有输入密码时无内容可保存。 */
const canSave = computed(() => !!password.value.trim() && !current.value?.busy);

/**
 * 「保存并连接」：先用输入的密码连接，**成功后再**保存为会话凭据。
 *
 * 保存放在连接成功之后：认证失败（密码错误）时不写入错误密码，避免覆盖
 * 会话里原本可用的凭据；连接成功才代表这组凭据有效。
 */
async function submitAndSave() {
  const req = current.value;
  if (!req || req.busy || !canSave.value) return;
  const pw = password.value;
  const ok = await terminals.retryWithManualAuth(pw, otp.value);
  if (!ok) return;
  try {
    await savePasswordToSession(req.session, pw);
    ElMessage.success("已保存密码，下次连接将自动使用");
  } catch (e) {
    // 连接已成功，保存失败只提示（密码仍可在会话编辑框中重新保存）。
    ElMessage.warning("已连接，但保存密码失败：" + String(e));
  }
}

/**
 * 把密码保存为会话的密码凭据并更新会话配置（认证方式改为密码）。
 *
 * - 会话原本就是密码认证且已有凭据：原地更新该凭据（同一条凭据被多个会话
 *   共享时一并生效）；其它情况新建凭据，绝不覆盖原私钥凭据；
 * - 用 sessions store 中的**最新**会话对象写回：页签持有的可能是编辑前的
 *   旧快照，直接写旧对象会把名称/分组等字段回滚；
 * - 会话保存失败时清理刚新建的凭据，避免留下无人引用的孤儿。
 */
async function savePasswordToSession(session: Session, pw: string) {
  const latest = sessionsStore.sessions.find((s) => s.id === session.id) ?? session;
  const reuseId = latest.authType === AuthType.Password ? latest.credentialId : null;
  const credentialId = reuseId ?? crypto.randomUUID();
  await credentialSave({
    id: credentialId,
    name: `${latest.name} · password`,
    kind: "password",
    value: pw,
  });
  try {
    await sessionsStore.saveSession({
      ...latest,
      authType: AuthType.Password,
      credentialId,
      // 密码认证不再使用私钥文件（与新建/编辑会话保存密码时一致）。
      keyPath: null,
      updatedAt: new Date().toISOString(),
    });
  } catch (e) {
    if (!reuseId) {
      await credentialDelete(credentialId).catch(() => {
        /* 忽略清理失败 */
      });
    }
    throw e;
  }
}

/**
 * 取消：任何状态都可取消。重试进行中取消会立即关闭弹窗，store 标记 cancelled，
 * 重试返回后丢弃结果（连接成功则断开新实例）。
 */
function cancel() {
  terminals.cancelManualAuth();
}

/** 选中某条 TOTP 后，把当前验证码填入验证码输入框。 */
async function fillTotp(entryId: string) {
  try {
    const code = await totpGenerate(entryId);
    otp.value = code.code;
  } catch (e) {
    ElMessage.error("获取验证码失败: " + String(e));
  }
}

function totpLabel(entry: TotpEntry): string {
  return [entry.issuer, entry.account].filter(Boolean).join(" / ");
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :show-close="false"
    :close-on-click-modal="false"
    :close-on-press-escape="false"
    width="440px"
    append-to-body
  >
    <template #header>
      <div class="auth-dialog-title">
        <el-icon><Key /></el-icon>
        <span>SSH 认证失败</span>
      </div>
    </template>

    <template v-if="current">
      <p class="auth-dialog-desc">
        <span class="auth-target">{{ current.session.username }}@{{ current.session.host }}:{{ current.session.port }}</span>
        认证失败，请手动输入凭据重试。
      </p>
      <p v-if="current.error" class="auth-error">{{ current.error }}</p>

      <div class="auth-form">
        <div class="auth-field">
          <label class="auth-label">密码</label>
          <el-input
            v-model="password"
            type="password"
            show-password
            clearable
            placeholder="留空则使用已保存的凭据"
            :autofocus="true"
            @keyup.enter="submit"
          />
        </div>
        <div class="auth-field">
          <label class="auth-label">口令码 / 验证码（二次认证，可选）</label>
          <el-input
            v-model="otp"
            clearable
            placeholder="服务器要求动态口令时填写"
            @keyup.enter="submit"
          />
        </div>

        <div v-if="totpEntries.length > 0" class="auth-field">
          <label class="auth-label">使用 TOTP 验证码</label>
          <el-select
            placeholder="选择已保存的 TOTP 条目"
            style="width: 100%"
            @change="(id: string) => fillTotp(id)"
          >
            <el-option
              v-for="entry in totpEntries"
              :key="entry.id"
              :value="entry.id"
              :label="totpLabel(entry)"
            />
          </el-select>
        </div>
      </div>
    </template>

    <template #footer>
      <!-- 取消始终可用：重试进行中取消会丢弃本次结果（含断开已建立的新连接） -->
      <el-button @click="cancel">取消</el-button>
      <!-- 保存并连接：连接成功后把输入的密码存为会话凭据；密码为空时禁用
           （用 span 包裹，禁用按钮上才能唤起 tooltip） -->
      <el-tooltip
        :content="
          canSave
            ? '连接成功后把该密码保存到会话，下次连接自动使用'
            : '输入密码后可保存到会话'
        "
        placement="top"
        :show-after="300"
      >
        <span class="auth-save-wrap">
          <el-button :disabled="!canSave" @click="submitAndSave">
            保存并连接
          </el-button>
        </span>
      </el-tooltip>
      <el-button type="primary" :loading="current?.busy" @click="submit">
        重试连接
      </el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.auth-dialog-title {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: var(--app-font-size-lg);
  font-weight: 600;
  color: var(--el-text-color-primary);
}

.auth-dialog-desc {
  margin: 0 0 8px;
  font-size: 13px;
  color: var(--el-text-color-regular);
  line-height: 1.6;
}

.auth-target {
  color: var(--el-color-primary);
  font-weight: 600;
}

.auth-error {
  margin: 0 0 12px;
  padding: 8px 10px;
  font-size: 12px;
  color: var(--el-color-danger);
  background: var(--el-color-danger-light-9);
  border-radius: var(--app-radius-xs);
  word-break: break-all;
}

.auth-form {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.auth-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.auth-label {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

/* 包裹「保存并连接」按钮：禁用态也能悬浮出提示；两侧留出与相邻按钮的间距
   （span 打断了 el-button 相邻选择器自带的 margin）。 */
.auth-save-wrap {
  display: inline-block;
  margin: 0 12px;
}
</style>
