<!--
  FileAccountDialog.vue — 文件账号（S3 / FTP / FTPS / SMB / NFS）新建 / 编辑表单

  协议字段按 kind 切换：
  - S3：Endpoint / Region / Bucket / 寻址风格 / AccessKey + SecretKey
  - FTP / FTPS：主机 / 端口 / 初始目录 / 用户名 / 密码（FTPS 另有隐式开关与证书选项）
  - SMB：主机 / 端口 / 共享名 / 起始子目录 / 域 / 用户名 / 密码
  - NFS：主机 / 端口 / 导出路径 / 起始子目录 / 版本 / UID / GID / 非特权端口 / MOUNT 端口

  凭据：S3 用 kind="s3_credential"（AK/SK JSON）；FTP/FTPS/SMB 用
  kind="file_credential"（{"password":"..."}）；NFS 无凭据（AUTH_SYS）。
  编辑时密码留空表示不修改原凭据。
-->
<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { ElMessage } from "element-plus";
import type { FormInstance, FormRules } from "element-plus";
import { credentialDelete, credentialSave } from "@/api/vault";
import { defaultFileAccountOptions, fileAccountSave } from "@/api/fileBackend";
import type { FileAccount, FileAccountOptions, FileBackendKind } from "@/api/fileBackend";

const props = withDefaults(
  defineProps<{
    visible: boolean;
    /** 传入则编辑，否则新建。 */
    account?: FileAccount | null;
  }>(),
  { account: null },
);

const emit = defineEmits<{
  (e: "update:visible", v: boolean): void;
  (e: "saved", a: FileAccount): void;
}>();

/** 与后端保险库约定的凭据 kind（见 file_accounts_repo）。 */
const KIND_S3_CREDENTIAL = "s3_credential";
const KIND_FILE_CREDENTIAL = "file_credential";

interface FormState {
  kind: FileBackendKind;
  name: string;
  // S3
  endpoint: string;
  region: string;
  bucket: string;
  pathStyle: boolean;
  accessKey: string;
  secretKey: string;
  // FTP / FTPS / SMB / NFS
  host: string;
  port?: number;
  basePath: string;
  username: string;
  password: string;
  // FTPS
  implicitTls: boolean;
  acceptInvalidCerts: boolean;
  // SMB
  domain: string;
  // NFS
  nfsVersion: string;
  uid?: number;
  gid?: number;
  noresvport: boolean;
  mountPort?: number;
}

const formRef = ref<FormInstance>();
const saving = ref(false);

function defaultPort(kind: FileBackendKind): number {
  switch (kind) {
    case "ftp":
      return 21;
    case "ftps":
      return 21;
    case "smb":
      return 445;
    case "nfs":
      return 2049;
    default:
      return 0;
  }
}

function emptyForm(kind: FileBackendKind = "s3"): FormState {
  return {
    kind,
    name: "",
    endpoint: kind === "s3" ? "https://s3.amazonaws.com" : "",
    region: kind === "s3" ? "us-east-1" : "",
    bucket: "",
    pathStyle: true,
    accessKey: "",
    secretKey: "",
    host: "",
    port: defaultPort(kind),
    basePath: "",
    username: "",
    password: "",
    implicitTls: false,
    acceptInvalidCerts: false,
    domain: "",
    nfsVersion: "3",
    uid: undefined,
    gid: undefined,
    noresvport: false,
    mountPort: undefined,
  };
}

const form = ref<FormState>(emptyForm());

const isEdit = computed(() => !!props.account);
const dialogTitle = computed(() => (isEdit.value ? "编辑文件账号" : "新建文件账号"));
const isS3 = computed(() => form.value.kind === "s3");
const isFtp = computed(() => form.value.kind === "ftp");
const isFtps = computed(() => form.value.kind === "ftps");
const isSmb = computed(() => form.value.kind === "smb");
const isNfs = computed(() => form.value.kind === "nfs");
const usesPassword = computed(() => isFtp.value || isFtps.value || isSmb.value);

/**
 * TOS（火山引擎）原生域名提醒。
 * 原生接口（tos-<region>.volces.com）使用 TOS4-HMAC-SHA256 签名，与 S3 客户端
 * 的 AWS SigV4 不兼容，必须改用 S3 兼容域名 tos-s3-<region>.volces.com。
 */
const tosEndpointHint = computed(() => {
  const ep = form.value.endpoint.trim().toLowerCase();
  if (!ep.includes(".volces.com") || ep.includes("tos-s3")) return "";
  return "检测到 TOS 原生域名（tos-xxx.volces.com）：原生接口使用 TOS4 签名，S3 客户端连不上（会报权限不足）。请改用 S3 兼容域名 tos-s3-<region>.volces.com（如 tos-s3-cn-beijing.volces.com），Region 填对应代码（如 cn-beijing），并保持 Path-style。";
});

const protocolHint = computed(() => {
  switch (form.value.kind) {
    case "ftp":
      return "被动模式、二进制传输；用户名留空时为匿名登录（anonymous）。";
    case "ftps":
      return "显式 FTPS 默认端口 21（AUTH TLS）；隐式 FTPS 默认端口 990。自签名/内网证书可勾选「接受无效证书」。";
    case "smb":
      return "支持 SMB2/3（不支持 SMB1）。共享名如 public；用户名留空会尝试来宾会话，域可留空。";
    case "nfs":
      return "NFSv3 默认；v4.0/4.1/4.2 需服务器支持。使用 AUTH_SYS（UID/GID）标识身份，不支持 Kerberos。服务器 export 配置 insecure 时勾选「非特权源端口」。";
    default:
      return "";
  }
});

const portHint = computed(() => {
  switch (form.value.kind) {
    case "ftp":
      return "默认 21；留空/0 使用默认值。";
    case "ftps":
      return form.value.implicitTls
        ? "隐式 FTPS 默认 990；留空/0 使用默认值。"
        : "显式 FTPS 默认 21；留空/0 使用默认值。";
    case "smb":
      return "默认 445；留空/0 使用默认值。";
    case "nfs":
      return "默认 2049；留空/0 使用默认值。";
    default:
      return "";
  }
});

const formRules = computed<FormRules>(() => {
  const rules: FormRules = {
    name: [{ required: true, message: "请输入名称", trigger: "blur" }],
  };
  if (isS3.value) {
    rules.endpoint = [{ required: true, message: "请输入 Endpoint", trigger: "blur" }];
    rules.bucket = [{ required: true, message: "请输入 Bucket", trigger: "blur" }];
  } else {
    rules.host = [{ required: true, message: "请输入主机地址", trigger: "blur" }];
    if (isSmb.value) {
      rules.bucket = [{ required: true, message: "请输入共享名", trigger: "blur" }];
    }
  }
  return rules;
});

/** 弹窗显示时根据 account 初始化表单。 */
watch(
  () => props.visible,
  (v) => {
    if (!v) return;
    if (props.account) {
      const a = props.account;
      Object.assign(form.value, {
        kind: a.kind,
        name: a.name,
        endpoint: a.endpoint,
        region: a.region,
        bucket: a.bucket,
        pathStyle: a.pathStyle,
        accessKey: "",
        secretKey: "",
        host: a.host,
        port: a.port > 0 ? a.port : defaultPort(a.kind),
        basePath: a.basePath,
        username: a.username,
        password: "",
        implicitTls: a.options?.implicitTls ?? false,
        acceptInvalidCerts: a.options?.acceptInvalidCerts ?? false,
        domain: a.options?.domain ?? "",
        nfsVersion: a.options?.nfsVersion || "3",
        uid: a.options?.uid ?? undefined,
        gid: a.options?.gid ?? undefined,
        noresvport: a.options?.noresvport ?? false,
        mountPort: a.options?.mountPort ?? undefined,
      } satisfies FormState);
    } else {
      Object.assign(form.value, emptyForm("s3"));
    }
    formRef.value?.clearValidate();
  },
);

/** 新建时切换协议：重置协议相关字段与端口默认值。 */
watch(
  () => form.value.kind,
  (kind) => {
    if (isEdit.value) return;
    form.value.port =
      kind === "ftps" && form.value.implicitTls ? 990 : defaultPort(kind);
    if (kind !== "ftps") {
      form.value.implicitTls = false;
      form.value.acceptInvalidCerts = false;
    }
    formRef.value?.clearValidate();
  },
);

/** FTPS 显式/隐式切换时，若端口仍是另一模式的默认值则同步更新。 */
watch(
  () => form.value.implicitTls,
  (implicit) => {
    if (!isFtps.value) return;
    if (
      form.value.port === 21 ||
      form.value.port === 990 ||
      !form.value.port
    ) {
      form.value.port = implicit ? 990 : 21;
    }
  },
);

function genId(): string {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
    return crypto.randomUUID();
  }
  return "file_" + Date.now().toString(36) + Math.random().toString(36).slice(2, 8);
}

function close() {
  emit("update:visible", false);
}

function buildOptions(): FileAccountOptions {
  if (isS3.value) return defaultFileAccountOptions();
  return {
    implicitTls: isFtps.value ? form.value.implicitTls : false,
    acceptInvalidCerts: isFtps.value ? form.value.acceptInvalidCerts : false,
    domain: isSmb.value ? form.value.domain.trim() : "",
    nfsVersion: isNfs.value ? form.value.nfsVersion : "3",
    uid: isNfs.value ? form.value.uid ?? null : null,
    gid: isNfs.value ? form.value.gid ?? null : null,
    noresvport: isNfs.value ? form.value.noresvport : false,
    mountPort: isNfs.value ? form.value.mountPort ?? null : null,
  };
}

async function submit() {
  if (!formRef.value) return;
  try {
    await formRef.value.validate();
  } catch {
    return;
  }
  saving.value = true;
  // 本次新建的凭据 id（编辑已有凭据时为 null）：账号保存失败时补偿删除，避免孤儿。
  let createdCredId: string | null = null;
  try {
    const base = props.account;
    const name = form.value.name.trim();
    let credentialId = base?.credentialId ?? null;

    if (isS3.value) {
      // 凭据非空 → 保存（更新）为 s3_credential；value 存 JSON {access_key, secret_key}。
      const ak = form.value.accessKey.trim();
      const sk = form.value.secretKey.trim();
      if (!!ak !== !!sk) {
        ElMessage.error("AccessKey 与 SecretKey 必须同时填写，或同时留空");
        return;
      }
      if (ak && sk) {
        credentialId = await credentialSave({
          id: base?.credentialId ?? undefined,
          name: `s3:${name}`,
          kind: KIND_S3_CREDENTIAL,
          value: JSON.stringify({ access_key: ak, secret_key: sk }),
        });
        if (!base?.credentialId) createdCredId = credentialId;
      } else if (!credentialId) {
        ElMessage.error("请填写 AccessKey 与 SecretKey");
        return;
      }
    } else if (isNfs.value) {
      // NFS 使用 AUTH_SYS，没有密码凭据。
      credentialId = null;
    } else if (form.value.password) {
      // FTP/FTPS/SMB：仅存密码；用户名在账号行上明文保存。
      credentialId = await credentialSave({
        id: base?.credentialId ?? undefined,
        name: `${form.value.kind}:${name}`,
        kind: KIND_FILE_CREDENTIAL,
        value: JSON.stringify({ password: form.value.password }),
      });
      if (!base?.credentialId) createdCredId = credentialId;
    } else if (!credentialId) {
      // 新建且未填密码：FTP 匿名 / SMB 来宾可用空密码，无需凭据。
      credentialId = null;
    }

    const now = new Date().toISOString();
    const account: FileAccount = {
      id: base?.id ?? genId(),
      name,
      kind: form.value.kind,
      endpoint: isS3.value ? form.value.endpoint.trim() : "",
      region: isS3.value ? form.value.region.trim() || "us-east-1" : "",
      bucket:
        isS3.value || isSmb.value || isNfs.value
          ? form.value.bucket.trim()
          : "",
      credentialId,
      pathStyle: isS3.value ? form.value.pathStyle : true,
      host: isS3.value ? "" : form.value.host.trim(),
      port: isS3.value ? 0 : form.value.port ?? 0,
      basePath: isS3.value ? "" : form.value.basePath.trim(),
      username: usesPassword.value ? form.value.username.trim() : "",
      options: buildOptions(),
      sortOrder: base?.sortOrder ?? 0,
      createdAt: base?.createdAt ?? now,
      updatedAt: now,
    };

    await fileAccountSave(account);
    ElMessage.success(isEdit.value ? "已保存修改" : "已新建文件账号");
    emit("saved", account);
    close();
  } catch (e: unknown) {
    // 新建场景下账号保存失败：补偿删除刚创建的凭据，避免孤儿。
    if (createdCredId) {
      await credentialDelete(createdCredId).catch(() => {});
    }
    const msg = e instanceof Error ? e.message : String(e);
    ElMessage.error("保存失败：" + msg);
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="dialogTitle"
    width="560px"
    :close-on-click-modal="false"
    append-to-body
    @update:model-value="close"
  >
    <el-form ref="formRef" :model="form" :rules="formRules" label-width="104px">
      <el-form-item label="协议">
        <el-select v-model="form.kind" :disabled="isEdit" class="full-width">
          <el-option label="S3 / 兼容对象存储" value="s3" />
          <el-option label="FTP" value="ftp" />
          <el-option label="FTPS（TLS）" value="ftps" />
          <el-option label="SMB / CIFS" value="smb" />
          <el-option label="NFS" value="nfs" />
        </el-select>
      </el-form-item>
      <el-form-item label="名称" prop="name">
        <el-input v-model="form.name" placeholder="如 生产环境 / 备份 NAS" />
      </el-form-item>

      <!-- S3 -->
      <template v-if="isS3">
        <el-form-item label="Endpoint" prop="endpoint">
          <el-input
            v-model="form.endpoint"
            placeholder="https://s3.amazonaws.com 或 https://minio.local:9000"
          />
          <div v-if="tosEndpointHint" class="warn-text">{{ tosEndpointHint }}</div>
        </el-form-item>
        <el-form-item label="Region">
          <el-input v-model="form.region" placeholder="us-east-1（MinIO 可填任意）" />
        </el-form-item>
        <el-form-item label="Bucket" prop="bucket">
          <el-input v-model="form.bucket" placeholder="bucket 名称" />
        </el-form-item>
        <el-form-item label="寻址风格">
          <el-switch
            v-model="form.pathStyle"
            active-text="Path-style"
            inactive-text="Virtual-hosted"
            inline-prompt
          />
          <div class="hint-text">
            Path-style：URL 为 <code>endpoint/bucket/key</code>（MinIO / 自建存储推荐）。
            Virtual-hosted：URL 为 <code>bucket.host/key</code>（AWS S3 默认）。带端口或路径前缀的 endpoint 请保持 Path-style。
          </div>
        </el-form-item>
        <el-form-item label="AccessKey">
          <el-input
            v-model="form.accessKey"
            :placeholder="isEdit ? '留空表示不修改原凭据' : '请输入 AccessKey'"
          />
        </el-form-item>
        <el-form-item label="SecretKey">
          <el-input
            v-model="form.secretKey"
            type="password"
            show-password
            :placeholder="isEdit ? '留空表示不修改原凭据' : '请输入 SecretKey'"
          />
        </el-form-item>
      </template>

      <!-- FTP / FTPS / SMB / NFS -->
      <template v-else>
        <el-form-item label="主机" prop="host">
          <el-input v-model="form.host" placeholder="主机名或 IP，如 nas.local / 192.168.1.10" />
        </el-form-item>
        <el-form-item label="端口">
          <el-input-number v-model="form.port" :min="0" :max="65535" controls-position="right" />
          <div class="hint-text">{{ portHint }}</div>
        </el-form-item>

        <template v-if="isFtp || isFtps">
          <el-form-item label="用户名">
            <el-input
              v-model="form.username"
              :placeholder="isEdit ? '留空表示匿名登录' : '留空为匿名登录'"
            />
          </el-form-item>
          <el-form-item label="密码">
            <el-input
              v-model="form.password"
              type="password"
              show-password
              :placeholder="isEdit ? '留空表示不修改原密码' : '匿名登录可留空'"
            />
          </el-form-item>
          <el-form-item label="初始目录">
            <el-input v-model="form.basePath" placeholder="可选，如 /pub；留空为登录后的默认目录" />
          </el-form-item>
          <template v-if="isFtps">
            <el-form-item label="加密方式">
              <el-switch
                v-model="form.implicitTls"
                active-text="隐式"
                inactive-text="显式"
                inline-prompt
              />
              <div class="hint-text">
                隐式 FTPS：TLS 从连接建立即开始（默认 990）。显式 FTPS：先明文连接，再 AUTH TLS（默认 21）。
              </div>
            </el-form-item>
            <el-form-item label="证书校验">
              <el-switch v-model="form.acceptInvalidCerts" active-text="接受无效证书" />
              <div class="warn-text">
                仅用于自签名/内网证书。开启后不再校验服务器证书链与主机名，请确认网络可信。
              </div>
            </el-form-item>
          </template>
        </template>

        <template v-if="isSmb">
          <el-form-item label="共享名" prop="bucket">
            <el-input v-model="form.bucket" placeholder="Share 名称，如 public" />
          </el-form-item>
          <el-form-item label="起始子目录">
            <el-input v-model="form.basePath" placeholder="可选，如 docs；留空为共享根" />
          </el-form-item>
          <el-form-item label="域">
            <el-input v-model="form.domain" placeholder="可选，如 CORP；留空为本地/工作组" />
          </el-form-item>
          <el-form-item label="用户名">
            <el-input v-model="form.username" placeholder="留空尝试来宾会话" />
          </el-form-item>
          <el-form-item label="密码">
            <el-input
              v-model="form.password"
              type="password"
              show-password
              :placeholder="isEdit ? '留空表示不修改原密码' : '来宾可留空'"
            />
          </el-form-item>
        </template>

        <template v-if="isNfs">
          <el-form-item label="导出路径">
            <el-input v-model="form.bucket" placeholder="如 /data/share；留空为服务器根导出 /" />
          </el-form-item>
          <el-form-item label="起始子目录">
            <el-input v-model="form.basePath" placeholder="可选，如 docs；留空为导出根" />
          </el-form-item>
          <el-form-item label="协议版本">
            <el-select v-model="form.nfsVersion" class="full-width">
              <el-option label="NFSv3（默认，兼容性最好）" value="3" />
              <el-option label="NFSv4.0" value="4.0" />
              <el-option label="NFSv4.1" value="4.1" />
              <el-option label="NFSv4.2" value="4.2" />
            </el-select>
          </el-form-item>
          <el-form-item label="UID / GID">
            <div class="inline-fields">
              <el-input-number v-model="form.uid" :min="0" :max="4294967295" placeholder="UID" />
              <el-input-number v-model="form.gid" :min="0" :max="4294967295" placeholder="GID" />
            </div>
            <div class="hint-text">AUTH_SYS 身份；留空使用系统默认（Windows 为 65534 / nobody）。</div>
          </el-form-item>
          <el-form-item label="源端口">
            <el-switch v-model="form.noresvport" active-text="使用非特权源端口" />
            <div class="hint-text">
              服务器 export 配置了 <code>insecure</code> 或普通用户运行时勾选；默认使用特权源端口（&lt;1024）。
            </div>
          </el-form-item>
          <el-form-item label="MOUNT 端口">
            <el-input-number
              v-model="form.mountPort"
              :min="0"
              :max="65535"
              controls-position="right"
              placeholder="留空自动发现"
            />
            <div class="hint-text">仅 NFSv3；留空通过 portmapper 发现，网络受限时可手填。</div>
          </el-form-item>
        </template>

        <div v-if="protocolHint" class="hint-text protocol-hint">{{ protocolHint }}</div>
      </template>
    </el-form>
    <template #footer>
      <el-button @click="close">取消</el-button>
      <el-button type="primary" :loading="saving" @click="submit">
        {{ isEdit ? "保存修改" : "新建账号" }}
      </el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.full-width {
  width: 100%;
}
.hint-text {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  line-height: 1.5;
  margin-top: 4px;
}
.hint-text code {
  background: var(--el-fill-color-light);
  padding: 1px 4px;
  border-radius: var(--app-radius-xs);
  font-size: 11px;
}
.warn-text {
  font-size: 12px;
  color: var(--el-color-warning);
  line-height: 1.5;
  margin-top: 4px;
}
.protocol-hint {
  margin: 2px 0 0 104px;
}
.inline-fields {
  display: flex;
  gap: 8px;
  width: 100%;
}
.inline-fields :deep(.el-input-number) {
  flex: 1;
}
</style>
