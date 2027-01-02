# Using tilth with an AI agent

`tilth install <agent>` adds tilth's MCP server to the agent's settings file. The agent then has tools to search, read and list code, to trace callers and dependencies, and to see what changed.

## Supported agents

```bash
tilth install claude-code      # ~/.claude.json
tilth install cursor           # ~/.cursor/mcp.json
tilth install windsurf         # ~/.codeium/windsurf/mcp_config.json
tilth install vscode           # .vscode/mcp.json (project scope)
tilth install claude-desktop   # macOS and Windows
tilth install opencode         # ~/.config/opencode/opencode.json
tilth install gemini           # ~/.gemini/settings.json
tilth install codex            # ~/.codex/config.toml
tilth install amp              # ~/.config/amp/settings.json
tilth install droid            # ~/.factory/mcp.json
tilth install antigravity      # ~/.gemini/antigravity/mcp_config.json
tilth install antigravity-cli  # ~/.gemini/config/mcp_config.json
tilth install zed              # ~/.config/zed/settings.json
tilth install copilot-cli      # ~/.copilot/mcp-config.json
tilth install augment          # ~/.augment/settings.json
tilth install kiro             # ~/.kiro/settings/mcp.json
tilth install kilo-code        # VS Code globalStorage (extension)
tilth install cline            # VS Code globalStorage (extension)
tilth install roo-code         # VS Code globalStorage (extension)
tilth install trae             # .trae/mcp.json (project scope)
tilth install qwen-code        # ~/.qwen/settings.json
tilth install crush            # ~/.config/crush/crush.json
tilth install pi               # ~/.pi/agent/mcp.json
tilth install rovo             # ~/.rovo/mcp.json
```

The settings hold the path of the program, so run the command again if you move it.

## Any other MCP client

Most clients take this entry under `mcpServers`. Some use another key or shape, so check your client's documentation.

```json
{
  "mcpServers": {
    "tilth": {
      "command": "tilth",
      "args": ["--mcp"]
    }
  }
}
```

## Editing files

`tilth install <agent> --edit`, or `"args": ["--mcp", "--edit"]`, adds the tool `tilth_write`. Every line the agent reads then carries a short hash:

```
42:a3f|  let x = compute();
43:f1b|  return x;
```

The agent names the lines to replace by number and hash. If those lines have changed since, the hashes no longer match. tilth then refuses the edit and shows what is there now. One call can change several files:

```json
{
  "files": [
    {
      "path": "src/auth.ts",
      "edits": [
        { "start": "42:a3f", "content": "  let x = recompute();" },
        { "start": "44:b2c", "end": "46:e1d", "content": "" }
      ]
    }
  ]
}
```

The idea comes from [The Harness Problem](https://blog.can.ac/2026/02/12/the-harness-problem/).

## When the agent keeps using its own search

Smaller models sometimes prefer the tools they came with. In Claude Code you can turn those off:

```bash
claude --disallowedTools "Bash,Grep,Glob"
```

## Without MCP

An agent with a shell can run `tilth` as a command. [skills/SKILL.md](../skills/SKILL.md) is a skill that teaches it how, and [AGENTS.md](../AGENTS.md) holds the instructions the MCP server sends.
