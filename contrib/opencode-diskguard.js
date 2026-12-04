// OpenCode plugin (V1 plugin API). Copy to ~/.config/opencode/plugins/.
// Not tested against a live OpenCode. The V2 plugin API needs a port.
import { spawnSync } from "node:child_process"

export const Diskguard = async () => ({
  "tool.execute.before": async (input, output) => {
    const hook = spawnSync("diskguard", ["hook"], {
      input: JSON.stringify({ tool_name: input.tool, tool_input: output.args }),
      encoding: "utf8",
    })
    if (hook.status === 2) throw new Error(hook.stderr)
  },
})
