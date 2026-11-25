<script setup lang="ts">
/**
 * 凭据页：把「密码与密钥」和「MFA 验证码」合并为一个导航入口。
 *
 * 两个子页各自维护列表状态、搜索与定时器；顶部通过分段切换，只挂载当前页
 * （MFA 的每秒 tick 不会在密钥页后台空转）。子页顶栏通过 leading 插槽
 * 注入切换控件，保证仍然是一行工具栏。
 */
import { ref, watch } from "vue";
import { useRoute } from "vue-router";
import CredentialTabs from "@/views/credentials/CredentialTabs.vue";
import KeyManagerView from "@/views/credentials/KeyManagerView.vue";
import MfaView from "@/views/credentials/MfaView.vue";

defineOptions({ name: "CredentialsView" });

type CredTab = "keys" | "mfa";

const route = useRoute();
/** 兼容旧 /mfa 地址（重定向带 ?tab=mfa），其余情况默认密码与密钥。 */
const tab = ref<CredTab>(route.query.tab === "mfa" ? "mfa" : "keys");
// 同一路由内 query 变化（旧地址重定向 / 导航）时同步标签。
watch(
  () => route.query.tab,
  (v) => {
    tab.value = v === "mfa" ? "mfa" : "keys";
  },
);
</script>

<template>
  <div class="credentials-view">
    <KeyManagerView v-if="tab === 'keys'">
      <template #leading>
        <CredentialTabs v-model="tab" />
      </template>
    </KeyManagerView>
    <MfaView v-else>
      <template #leading>
        <CredentialTabs v-model="tab" />
      </template>
    </MfaView>
  </div>
</template>

<style scoped lang="scss">
.credentials-view {
  height: 100%;
  min-height: 0;
}
</style>
