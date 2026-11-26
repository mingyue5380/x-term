import { defineStore } from "pinia";
import { ref } from "vue";
import {
  fileAccountDelete,
  fileAccountList,
  type FileAccount,
} from "@/api/fileBackend";

/**
 * 文件存储账号（S3 / FTP / FTPS / SMB / NFS）列表。
 *
 * 文件页的目标树、传输标签（fileTabs）与账号弹窗共用。此前是 FileExplorerView
 * 里的局部状态，页面拆成目标树 + 多标签后需要跨组件读取。
 */
export const useFileAccountsStore = defineStore("fileAccounts", () => {
  const accounts = ref<FileAccount[]>([]);
  const loaded = ref(false);

  async function load() {
    accounts.value = await fileAccountList();
    loaded.value = true;
  }

  async function remove(id: string) {
    await fileAccountDelete(id);
    accounts.value = accounts.value.filter((a) => a.id !== id);
  }

  return { accounts, loaded, load, remove };
});
