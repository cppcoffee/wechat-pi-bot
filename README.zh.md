# wechat-pi-bot

[English](README.md) · 简体中文

Rust 写的微信 iLink → Pi Agent 前台，只接收扫码者的私聊文本。回复发回该会话，其他人的私聊和群聊会被忽略。无需 OpenClaw 或公网 Webhook。

## 环境要求

- macOS 或 Linux
- Rust 1.89+
- Pi 1.10 CLI，已登录可用的模型

## 运行

```sh
pi --print --no-session '请回复 OK'
cargo run --release -- login   # 用手机微信扫描二维码并确认绑定
cargo run --release -- run     # 开始监听私聊
```

`login` 和 `run` 要在同一目录执行，运行期间保持机器开机。微信会话过期时，停止 `run` 再重新扫码。

## 配置

`run` 从启动目录读取可选的 [`config.toml`](config.toml)，修改后重启生效；省略的字段使用默认值。

| 字段 | 默认值 | 用途 |
| --- | --- | --- |
| `pi.timeout_secs` | `7200` | 每轮等待 Pi 回复的最长时间（秒） |
| `pi.working_directory` | `.` | Pi 的初始工作目录，相对路径基于启动目录；`/cd` 保存的目录优先 |
| `log.directory` | 系统日志目录 | 日志目录，相对路径基于启动目录 |
| `log.retain_days` | `7` | 轮转日志的保留天数 |
| `log.max_size_mib` | `20` | 单个日志文件的轮转阈值 |

项目附带的配置将日志写入 `logs/`。Pi 仍使用本机配置的模型。

## 微信对话命令

在已绑定的私聊里单独发送：

- `/h` 或 `/help`：显示当前支持的命令。
- `/ls`：列出当前工作目录中的文件和子目录，子目录名以 `/` 结尾，不递归。
- `/cd src`、`/cd ..` 或 `/cd /绝对路径`：切换 Pi 的工作目录，并开始新对话。带空格的目录名可直接写在后面，例如 `/cd My Project`。
- `/clear`：删除本机保存的当前对话内容并开始新对话。
- `/new`：开始新对话，不再沿用旧上下文。
- `/restart`：用 `execve` 原地重启机器人（PID 不变，状态锁随文件描述符自动释放并重新获取）。
- `/esc`：中断 Pi 正在进行的回答，等同于在 Pi 里按 Esc（Pi 会回 `Operation aborted`）；期间发送的其他消息会收到“正在忙”的提示。
- `/quit`、`/q` 或 `/exit`：结束当前对话；下一条普通消息会开始新对话，机器人继续运行。

`/clear` 只删除本机 Pi 会话文件，**无法删除微信客户端里的历史消息**，iLink 接口没有提供这类能力。

选中的工作目录保存在 `.wechat-pi-bot/state.toml`，重启后继续使用。

## 文件

- `.wechat-pi-bot/state.toml`：微信登录凭证、轮询游标、当前会话 ID 和工作目录。不要提交或分享。
- `.wechat-pi-bot/pi-agent-sessions/`：Pi 对话记录。
- `logs/`：运行日志，已排除在 Git 之外，不记录聊天正文或登录凭证。

## 注意事项

- Pi 以当前用户权限运行，并使用本机配置的工具。**这不是沙箱**，也不会逐次请求批准，只应绑定可信的微信账号。
- 消息及 Pi 读取的文件内容可能发送给配置的模型提供商。
- 文本串行处理，但 Pi 工作时仍会读取 `/esc`。Pi 以 RPC 模式运行，因此可以在不结束对话的情况下中断当前回合。回复会尽量简短以适配聊天窗口，超过 4000 字节会被截断。
- 机器人在调用 Pi 前先保存该批游标，因此崩溃或发送失败不会重放副作用；未完成的消息不会自动补发。

微信接口参考：[Tencent/openclaw-weixin](https://github.com/Tencent/openclaw-weixin) 2.4.10。
