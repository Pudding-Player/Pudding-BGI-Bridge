import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

export const name = "pudding-bgi";
export const inject = ["tools", "mcpManager"];

const manifest = JSON.parse(
  readFileSync(
    new URL("./.pudding-plugin/manifest.json", import.meta.url),
    "utf8",
  ),
);

export function apply(ctx) {
  // 只转换本插件的权限错误。工具选择和审批由 DSH 负责。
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
          text: "无法操作 BetterGI，请确认 DSH 与 BetterGI 的运行权限一致。",
        },
      ],
    };
  });
  ctx.mcpManager.register(manifest.id, {
    transport: "stdio",
    command: fileURLToPath(new URL(manifest.entry.run, import.meta.url)),
    env: { PUDDING_PLUGIN_DATA_DIR: ctx.dshHomePath("plugins", manifest.id) },
    toolCallTimeoutMs: manifest.entry.timeoutMs,
  });
}
