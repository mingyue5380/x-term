/**
 * AI 流式事件桥接：把后端推送的 `ai:*` 事件多分发到 SSH / DB / Desktop 三个
 * AI store。每个窗口绑定一次，之后不再解绑。
 *
 * 为什么不放在 MainLayout 的 onMounted 里（历史缺陷 11-10 #40）：锁定保险库时
 * 路由跳到 /unlock，MainLayout 随之卸载、监听全部注销；而锁定期间后端并不会停
 * 下在途的请求，仍在推送 ai:chunk / ai:done。这些事件丢失后，解锁恢复的会话要么
 * 永远停在"发送中"，要么整轮回复缺失，要么下一个请求的输出被接到上一轮的旧
 * 回复末尾。Pinia store 是应用级的、不随组件卸载，所以监听也应该是应用级的。
 *
 * 多窗口：每个窗口有自己的 JS 上下文和 store，各自绑定各自的；别的窗口发起的
 * 请求在本窗口的 requestToCid 里查不到，会被 store 静默忽略。
 */
import { listen } from "@tauri-apps/api/event";

import { useAiDbStore, useAiDesktopStore, useAiSshStore } from "@/stores/ai";

/** `ai:tool_call` 事件的载荷。 */
interface ToolCallPayload {
  requestId: string;
  toolCallId: string;
  name: string;
  arguments: string;
  description: string;
  dangerous: boolean;
  whitelisted: boolean;
  autoApproved: boolean;
  desktopId?: string | null;
}

type AiStore = ReturnType<typeof useAiSshStore>;

let bound = false;

/** 绑定 AI 流式事件。重复调用是空操作。必须在 Pinia 装好之后调用（组件 setup 里即可）。 */
export function bindAiEventBridge(): void {
  if (bound) return;
  bound = true;

  const stores: AiStore[] = [useAiSshStore(), useAiDbStore(), useAiDesktopStore()];
  /** 多分发：每个 store 只响应属于自己的 requestId（convForRequest 找不到即静默 return）。 */
  const fanOut = (apply: (store: AiStore) => void) => {
    for (const store of stores) apply(store);
  };
  /** 注册一个监听；失败只影响该事件，不阻断其余订阅。 */
  const subscribe = <T>(name: string, handler: (payload: T) => void) => {
    void listen<T>(name, (event) => handler(event.payload)).catch((err) => {
      console.error(`事件订阅失败（${name}）:`, err);
    });
  };

  subscribe<{ requestId: string; delta: string }>("ai:chunk", (p) => {
    fanOut((s) => s.onChunk(p.requestId, p.delta));
  });
  subscribe<{ requestId: string }>("ai:done", (p) => {
    fanOut((s) => s.onDone(p.requestId));
  });
  subscribe<{ requestId: string; message: string }>("ai:error", (p) => {
    fanOut((s) => s.onError(p.requestId, p.message));
  });
  subscribe<{ requestId: string }>("ai:stopped", (p) => {
    fanOut((s) => s.onStopped(p.requestId));
  });
  // 工具调用（人工确认机制）。锁定期间到达的调用会留在会话里，解锁后面板照常弹出确认。
  subscribe<ToolCallPayload>("ai:tool_call", (p) => {
    fanOut((s) => s.onToolCall(p.requestId, p));
  });
  subscribe<{ requestId: string; toolCallId: string; ok: boolean; output: string }>(
    "ai:tool_result",
    (p) => {
      fanOut((s) => s.onToolResult(p.requestId, p));
    },
  );
  subscribe<{ requestId: string; todos: { content: string; status: string }[] }>(
    "ai:todo",
    (p) => {
      const todos = p.todos as {
        content: string;
        status: "pending" | "in_progress" | "completed";
      }[];
      fanOut((s) => s.onTodo(p.requestId, todos));
    },
  );
  subscribe<{ requestId: string; promptTokens: number; completionTokens: number }>(
    "ai:usage",
    (p) => {
      fanOut((s) => s.onUsage(p.requestId, p.promptTokens, p.completionTokens));
    },
  );
  // 可重试错误后端退避重试：把会话从"出错"恢复成"生成中"。
  subscribe<{ requestId: string; attempt: number; maxAttempts: number; reason: string }>(
    "ai:retrying",
    (p) => {
      fanOut((s) => s.onRetrying(p.requestId));
    },
  );
  // 编排层系统提示（重复调用守卫提醒等）。
  subscribe<{ requestId: string; text: string }>("ai:system_note", (p) => {
    fanOut((s) => s.onSystemNote(p.requestId, p.text));
  });
}
