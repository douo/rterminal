# Local Rules

- Do not describe a coding task as completed, validated, or a working proof of concept unless the code compiles successfully first.
- If `build` or `cargo check` fails, treat the work as incomplete even if the implementation draft looks reasonable.
- Do not talk about tests until the project compiles.
- For implementation tasks, the minimum bar is: compile first, then test, then claim functionality.
- Codex 生成的操作步骤记录、排障备忘、实现日志等面向本项目内部/当前用户的文档默认使用中文；`README.md` 等面向外部读者或已有语言风格明确的文档保持原有语言和风格。

## 正式版发布规则

- 正式版 macOS 应用固定使用 bundle ID `local.agent-terminal`，并使用代码签名 identity `074B6E7241401A25C5E71A32F951B7BEE07A9CAC`（`Tiou's Local Self-Signed`）。禁止使用 ad-hoc 签名或其他 identity；安装前后都必须用 `codesign --verify --deep --strict` 验证，并确认 designated requirement 与现有正式版一致，避免 macOS TCC/辅助功能权限被当作新应用重新授权。
- 正式版安装到 `/Applications/Agent Terminal.app`。允许先复制到临时 staging 路径并验签，但替换完成后不得保留旧版本备份，也不得留下 staging 包。
- 每次正式版打包必须基于已提交的工作树；构建、签名、安装和最终验签全部成功后，为实际构建的提交创建一个不可复用的 annotated Git tag，格式为 `release-YYYYMMDD-HHMMSS`，时间使用 `Asia/Shanghai`。不得覆盖或移动已有 release tag；除非用户明确要求，不主动推送 tag。
