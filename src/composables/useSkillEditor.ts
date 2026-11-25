/**
 * 技能编辑弹窗的宿主逻辑（设置页「技能」分节与 AI 面板的技能管理弹窗共用）。
 *
 * 负责「打开哪个技能去编辑 / 新建」和「SkillDialog 保存后的落库」；列表本身的
 * 展示、启停与删除在 SkillList 里。新建技能的所属域由调用方给出（编辑时一律
 * 以技能自身的 domain 为准）。
 */
import { computed, ref } from "vue";
import { useSettingsStore } from "@/stores/settings";
import type { SkillConfig, SkillDomain } from "@/api/types";

export function useSkillEditor(newSkillDomain: () => SkillDomain) {
  const settings = useSettingsStore();
  /** 当前编辑的技能（SkillDialog 用）；null 表示新建。 */
  const editingSkill = ref<SkillConfig | null>(null);
  const skillDialogVisible = ref(false);

  /** SkillDialog 的 domain 参数：编辑时用技能自身的域，新建时由调用方决定。 */
  const dialogDomain = computed<SkillDomain>(
    () => editingSkill.value?.domain ?? newSkillDomain(),
  );

  function editSkill(s: SkillConfig) {
    editingSkill.value = s;
    skillDialogVisible.value = true;
  }

  function newSkill() {
    editingSkill.value = null;
    skillDialogVisible.value = true;
  }

  /** SkillDialog 保存回调：新建或更新，随后持久化。 */
  async function onSkillSaved(s: SkillConfig) {
    if (s.id) {
      // 编辑：更新已有。
      settings.updateSkill(s.id, {
        title: s.title,
        content: s.content,
        enabled: s.enabled,
      });
    } else {
      // 新建。
      settings.addSkill({
        title: s.title,
        content: s.content,
        enabled: s.enabled,
        domain: s.domain,
      });
    }
    await settings.save().catch(() => {});
  }

  return { editingSkill, skillDialogVisible, dialogDomain, editSkill, newSkill, onSkillSaved };
}
