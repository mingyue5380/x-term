<script setup lang="ts">
/**
 * 凭据页顶部切换：密码与密钥 / MFA 验证码。
 *
 * 放在各子页顶栏的行首（KeyManagerView / MfaView 的 leading 插槽），
 * 切换时由 CredentialsView 替换整页内容，两个子页互不干扰各自的统计与定时器。
 */
defineProps<{ modelValue: "keys" | "mfa" }>();
const emit = defineEmits<{
  (e: "update:modelValue", value: "keys" | "mfa"): void;
}>();
</script>

<template>
  <div class="cred-tabs" role="tablist" aria-label="凭据类型">
    <button
      type="button"
      role="tab"
      :aria-selected="modelValue === 'keys'"
      :class="{ active: modelValue === 'keys' }"
      @click="emit('update:modelValue', 'keys')"
    >
      <el-icon><Key /></el-icon>
      <span>密码与密钥</span>
    </button>
    <button
      type="button"
      role="tab"
      :aria-selected="modelValue === 'mfa'"
      :class="{ active: modelValue === 'mfa' }"
      @click="emit('update:modelValue', 'mfa')"
    >
      <el-icon><Iphone /></el-icon>
      <span>MFA 验证码</span>
    </button>
  </div>
</template>

<style scoped lang="scss">
.cred-tabs {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
  padding: 2px;
  border-radius: var(--app-radius-sm);
  background: var(--el-fill-color-light);
}
.cred-tabs button {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  height: 26px;
  padding: 0 10px;
  border: none;
  border-radius: var(--app-radius-xs);
  background: transparent;
  color: var(--el-text-color-secondary);
  font-family: inherit;
  font-size: 12px;
  cursor: pointer;
  white-space: nowrap;
  transition: background-color 0.15s ease, color 0.15s ease, box-shadow 0.15s ease;
}
.cred-tabs button .el-icon {
  font-size: 13px;
}
.cred-tabs button:hover:not(.active) {
  color: var(--el-color-primary);
}
.cred-tabs button.active {
  background: var(--el-bg-color-overlay);
  color: var(--el-color-primary);
  font-weight: 500;
  box-shadow: 0 1px 2px rgba(0, 0, 0, 0.08);
}
</style>
