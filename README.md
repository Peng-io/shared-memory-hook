# shared-memory-hook

跨 AI CLI 工具共享本地项目记忆的 `SessionStart` Hook（Rust 单文件二进制，零运行时依赖）。

在会话启动时自动读取同一工作区在其他 CLI 工具中维护的 `MEMORY.md` 索引并注入上下文，同时排除当前调用方自身已原生加载的记忆，避免重复注入。

## 记忆加载矩阵与协议适配

| 当前调用方 (`--client`) | 自动跳过（自身原生加载） | Hook 注入的外部记忆源 | 输出 JSON 协议 |
| :--- | :--- | :--- | :--- |
| `agy`（Antigravity CLI） | — | Qoder + Claude Code + CodeBuddy | `injectSteps[].systemMessage` |
| `claude`（Claude Code） | `~/.claude/projects/<slug>/memory/` | Qoder + CodeBuddy | `hookSpecificOutput.additionalContext` |
| `codebuddy`（CodeBuddy Code） | `~/.codebuddy/projects/<slug>/memory/`（含旧版 `memories/`） | Qoder + Claude Code | `hookSpecificOutput.additionalContext` |
| `qoder`（Qoder CLI） | `~/.qoder/projects/<slug>/memory/` | Claude Code + CodeBuddy | `hookSpecificOutput.additionalContext` |

### 主要特性

- **双层调用方识别**：优先读取 `--client <agy|claude|codebuddy|qoder>`（无法识别的值向 `stderr` 输出提示并回退自动推断）；未显式传参时根据 `stdin` 中的 `transcript_path` / `transcriptPath` 与字段命名风格自动推断。
- **按工具规则映射目录**：
  - Qoder / Claude Code：将路径中非 ASCII 字母数字字符替换为 `-`（如 `D:\work\my-project` → `D--work-my-project`）。
  - CodeBuddy：盘符小写、`/\:` 替换为 `-` 并折叠连续 `-`，超 255 字节按 UTF-8 字符边界截断并附加 djb2 base36 哈希；当新版 `projects/<slug>/memory/MEMORY.md` 缺失或无有效内容时，自动回退读取旧版 `~/.codebuddy/memories/<slug>`。
- **工作区与 Git 根解析**：优先取 `stdin` 的 `workspacePaths` 与 `cwd`；未传入时按客户端优先级读取项目目录环境变量（`CLAUDE_PROJECT_DIR` / `CODEBUDDY_PROJECT_DIR` / `QODER_PROJECT_DIR`，兼容 Windows `\\?\` 扩展前缀与 Git Bash `/d/...` 路径）与进程当前目录（`agy` 除外，避免误用 `hooks.json` 所在目录）。若工作区位于 Git 子目录或 linked worktree 内，自动补充对应仓库根目录以命中仓库级记忆。
- **长度预算与静默降噪**：自动跳过不存在、仅含标题占位（如 `# Memory Index`）的 `MEMORY.md`，非法输入或无命中时安全输出 `{}`；多源叠加超出预算（Claude Code 9,500 字符、其余客户端 24,000 字符）时优先保留较短来源并按行截断超长来源，附完整 `MEMORY.md` 路径提示。

## 构建与安装

需要 Rust 工具链（`edition = "2024"`）：

```bash
cargo build --release
```

将产物放到 `PATH` 中的目录（以 `~/.local/bin/` 为例）：

- **Windows (PowerShell)**：
  ```powershell
  Copy-Item target\release\shared-memory-hook.exe "$env:USERPROFILE\.local\bin\shared-memory-hook.exe" -Force
  ```
- **macOS / Linux**：
  ```bash
  install -m 755 target/release/shared-memory-hook ~/.local/bin/shared-memory-hook
  ```

## 各工具配置示例

> macOS / Linux 请将命令中的 `shared-memory-hook.exe` 替换为 `shared-memory-hook`。

### Antigravity CLI (`~/.gemini/config/hooks.json`)

```json
{
  "shared-project-memory": {
    "SessionStart": [
      {
        "type": "command",
        "command": "shared-memory-hook.exe --client agy",
        "timeout": 10
      }
    ]
  }
}
```

### Claude Code (`~/.claude/settings.json`)

在 `hooks` 字段下加入：

```json
{
  "hooks": {
    "SessionStart": [
      {
        "matcher": "startup|clear|compact",
        "hooks": [
          {
            "type": "command",
            "command": "shared-memory-hook.exe --client claude"
          }
        ]
      }
    ]
  }
}
```

### CodeBuddy Code (`~/.codebuddy/settings.json`)

在 `hooks` 字段下加入：

```json
{
  "hooks": {
    "SessionStart": [
      {
        "matcher": "startup|clear|compact",
        "hooks": [
          {
            "type": "command",
            "command": "shared-memory-hook.exe --client codebuddy"
          }
        ]
      }
    ]
  }
}
```

### Qoder CLI (`~/.qoder/settings.json`)

在 `hooks` 字段下加入：

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "shared-memory-hook.exe --client qoder"
          }
        ]
      }
    ]
  }
}
```

## 约束与说明

- 本工具只读外部 `MEMORY.md` 索引并提示完整 `memory` 目录路径，不修改任何工具的记忆文件。
- 为适配 Claude Code 对 `SessionStart` `additionalContext` 的 10,000 字符截断上限，Hook 内部对 `claude` 按 9,500 字符（其余客户端 24,000 字符）做多源公平预算与按行截断，超出部分会提示直接读取对应 `MEMORY.md`。
- `agy` 的 `SessionStart` 仅在新会话启动时触发一次；Claude Code 与 CodeBuddy 在配置 `matcher: "startup|clear|compact"` 后会在新建、清屏及压缩后自动重新注入。

## 本地验证

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```
