/**
 * 通用二分分屏布局树。
 *
 * 同一套树结构用于两层：
 * - 每个终端页签内部：叶子 id = 窗格 id（tab.panes 中的 TerminalPaneState.id）；
 * - 工作区（Workspace）：叶子 id = 页签 id（同时展示多个终端页）。
 *
 * 分支节点按方向二分，`ratio` 为第一个子树的空间占比（0.1 ~ 0.9，拖拽
 * 分隔条调节）。树操作均为纯函数：split/insert 在目标叶子处展开分支，
 * remove 移除叶子后兄弟子树上提 collapsing 父分支。
 */

/** 分屏方向：row = 左右并排（垂直分隔线）；col = 上下堆叠（水平分隔线）。 */
export type SplitDirection = "row" | "col";

export interface SplitLeafNode {
  type: "leaf";
  /** 叶子引用 id（调用方解释：终端页签内为窗格 id，工作区为页签 id）。 */
  id: string;
}

export interface SplitBranchNode {
  type: "branch";
  dir: SplitDirection;
  /** 第一个子树的空间占比（0.1 ~ 0.9）。 */
  ratio: number;
  children: [SplitNode, SplitNode];
}

export type SplitNode = SplitLeafNode | SplitBranchNode;

/**
 * 在目标叶子处拆分：叶子升级为分支，默认新叶子作为第二个子节点（出现在
 * 右侧 / 下侧）；`before = true` 时新叶子作为第一个子节点（左侧 / 上侧，
 * 原叶子后移）。未命中目标时原样返回。
 */
export function splitLeafNode(
  root: SplitNode,
  targetId: string,
  dir: SplitDirection,
  newId: string,
  before = false,
): SplitNode {
  if (root.type === "leaf") {
    if (root.id !== targetId) return root;
    const leaf: SplitNode = { type: "leaf", id: newId };
    return {
      type: "branch",
      dir,
      ratio: 0.5,
      children: before ? [leaf, root] : [root, leaf],
    };
  }
  root.children[0] = splitLeafNode(root.children[0], targetId, dir, newId, before);
  root.children[1] = splitLeafNode(root.children[1], targetId, dir, newId, before);
  return root;
}

/**
 * 在目标叶子处插入一棵已有的子树（工作区拖拽分屏：把来源标签的叶子插到
 * 落点侧）。目标叶子升级为分支，`subtree` 与原叶子按 `before` 决定前后
 * 顺序。未命中目标时原样返回。
 */
export function insertSubtree(
  root: SplitNode,
  targetId: string,
  dir: SplitDirection,
  subtree: SplitNode,
  before = false,
): SplitNode {
  if (root.type === "leaf") {
    if (root.id !== targetId) return root;
    return {
      type: "branch",
      dir,
      ratio: 0.5,
      children: before ? [subtree, root] : [root, subtree],
    };
  }
  root.children[0] = insertSubtree(root.children[0], targetId, dir, subtree, before);
  root.children[1] = insertSubtree(root.children[1], targetId, dir, subtree, before);
  return root;
}

/**
 * 移除目标叶子：兄弟子树上提 collapsing 父分支。返回新的根节点；树被
 * 清空（只剩目标叶子）时返回 null。
 */
export function removeLeafNode(root: SplitNode, targetId: string): SplitNode | null {
  if (root.type === "leaf") {
    return root.id === targetId ? null : root;
  }
  const a = removeLeafNode(root.children[0], targetId);
  const b = removeLeafNode(root.children[1], targetId);
  if (!a && !b) return null;
  if (!a) return b;
  if (!b) return a;
  root.children = [a, b];
  return root;
}

/** 替换目标叶子的引用 id（激活标签切换时分屏位置保持不变）。 */
export function replaceLeafId(root: SplitNode, targetId: string, newId: string): SplitNode {
  if (root.type === "leaf") {
    return root.id === targetId ? { type: "leaf", id: newId } : root;
  }
  root.children[0] = replaceLeafId(root.children[0], targetId, newId);
  root.children[1] = replaceLeafId(root.children[1], targetId, newId);
  return root;
}

/** 按布局顺序收集全部叶子 id（导航 / 分屏顺序基准）。 */
export function collectLeafIds(root: SplitNode): string[] {
  if (root.type === "leaf") return [root.id];
  return [...collectLeafIds(root.children[0]), ...collectLeafIds(root.children[1])];
}

/** 子树是否包含指定叶子（最大化窗格时分支只保留包含它的孩子）。 */
export function subtreeHas(root: SplitNode, id: string): boolean {
  if (root.type === "leaf") return root.id === id;
  return subtreeHas(root.children[0], id) || subtreeHas(root.children[1], id);
}
