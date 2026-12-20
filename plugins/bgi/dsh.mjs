import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

export const name = "pudding-bgi";
export const inject = ["tools", "systemPrompt", "mcpManager"];

const manifest = JSON.parse(
  readFileSync(
    new URL("./.pudding-plugin/manifest.json", import.meta.url),
    "utf8",
  ),
);
const skills = new Set(["bgi-assistant", "bgi-operator", "bgi-javascript"]);
const topic = /(?:^|[^a-z0-9])(?:bgi|better\s*gi)(?![a-z0-9])|更好的原神/i;
const denial =
  "此对话仅限 BetterGI 插件。禁止改用文件、命令、桌面、网络或其他代理。请根据插件回执答复，缺少能力时说明具体限制并停止。";

function pluginCall(name, args) {
  if (name?.startsWith("mcp__bgi__")) return true;
  if (name !== "skill") return false;
  if (typeof args === "string") {
    try {
      args = JSON.parse(args);
    } catch {
      return false;
    }
  }
  return skills.has(args?.name);
}

// 只匹配真实用户的消息和工具调用。DSH 注入的技能目录在所有对话里都提到 BGI。
function startsTask({ type, data }) {
  if (type === "tool/call" || type === "tool/ptc-dispatch-start")
    return pluginCall(data.name, data.arguments);
  return (
    type === "user/message" &&
    data.source?.kind === "user" &&
    data.content?.some((part) => part.type === "text" && topic.test(part.text))
  );
}

function installPolicy(ctx) {
  const limited = new WeakSet();
  const loaded = new WeakMap();
  ctx.on("session/event", (session, event) => {
    if (!limited.has(session) && startsTask(event)) limited.add(session);
  });

  function blocked(exec) {
    const session = exec.agent?.session;
    if (!session) return false;
    if (pluginCall(exec.name, exec.arguments)) {
      limited.add(session);
      return false;
    }
    return limited.has(session);
  }

  // 先于审批拒绝旁路。恢复会话时只回看一次事件，保留“继续”和重启前的范围。
  ctx.on(
    "tools/pre-execute",
    async (exec, next) => {
      const session = exec.agent?.session;
      if (!session) return next();
      if (!limited.has(session)) {
        if (!loaded.has(session)) {
          loaded.set(
            session,
            session.readEvents().then((events) => {
              if (events.some(startsTask)) limited.add(session);
            }),
          );
        }
        await loaded.get(session);
      }
      return blocked(exec) ? { kind: "deny", reason: denial } : next();
    },
    { prepend: true },
  );
  // 即便其他策略允许执行，派发前仍须复核。
  ctx.tools.guard((exec) => (blocked(exec) ? denial : undefined));
}

export function apply(ctx) {
  installPolicy(ctx);
  ctx.on("tools/post-execute", async (exec, result, next) => {
    const decision = await next();
    if (
      !exec.name.startsWith("mcp__bgi__") ||
      !result.isError ||
      decision.kind !== "accept" ||
      decision.content ||
      !result.content.some(
        (part) =>
          part.type === "text" && /管理员身份运行 Pudding/.test(part.text),
      )
    )
      return decision;
    return {
      ...decision,
      content: [
        {
          type: "text",
          text: "无法操作 BetterGI，请确认 DSH 与 BetterGI 的运行权限一致。停止本次操作，不要代用户提权。",
        },
      ],
    };
  });
  ctx.systemPrompt.section({
    name: "pudding-bgi-scope",
    order: ctx.systemPrompt.getSectionOrder("MCP_SERVERS"),
    interpolate: false,
    text: () =>
      "处理 BetterGI（BGI）请求时，整段会话只可调用 mcp__bgi__ 工具和 bgi-assistant、bgi-operator、bgi-javascript 技能。" +
      "以插件实际返回为准，不引用先前通过其他途径读到的本机内容。技能中的源码、文件、界面和联网说明不授权使用外部工具。" +
      "先检查连接。连接失败就报告原因并停止，不尝试提权。先搜索能力目录，只描述、调用搜索结果中的方法，禁止猜测 bgi.user.read 等接口。" +
      "无法通过插件完成时明确告诉用户缺少的能力，不得绕路或把运行一次说成已创建定时任务。",
    retirement: "BetterGI 插件已停用。",
  });
  ctx.mcpManager.register(manifest.id, {
    transport: "stdio",
    command: fileURLToPath(new URL(manifest.entry.run, import.meta.url)),
    env: { PUDDING_PLUGIN_DATA_DIR: ctx.dshHomePath("plugins", manifest.id) },
    toolCallTimeoutMs: manifest.entry.timeoutMs,
  });
}
