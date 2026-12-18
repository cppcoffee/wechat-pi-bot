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

## 后台托管

### macOS（launchd）

用当前 macOS 用户安装 LaunchAgent。它在用户登录时启动 bot，进程退出后自动拉起。先在工程目录运行 `cargo build --locked --release`，再复制模板。

```sh
mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
plist="$HOME/Library/LaunchAgents/com.wechat-pi-bot.plist"
cp deploy/launchd/com.wechat-pi-bot.plist "$plist"
open -e "$plist"
```

在模板里把 `/Users/YOUR_USER` 换成实际家目录，并把二进制路径改成实际构建位置。`launchd` 不加载终端的 shell 配置。如果 Pi 或 Node 装在模板未列出的目录，把 `command -v pi` 和 `command -v node` 所显示的路径的父目录加到 `PATH`。

模板以家目录为启动目录。在同一目录完成过微信绑定就可以沿用。首次绑定时，先停止前台 bot，在 `WorkingDirectory` 下用上述二进制的绝对路径执行 `login`。

```sh
plutil -lint "$plist"
launchctl bootstrap "gui/$(id -u)" "$plist"
launchctl print "gui/$(id -u)/com.wechat-pi-bot"
```

要停止托管，运行 `launchctl bootout "gui/$(id -u)" "$plist"`。启动错误见 `~/Library/Logs/wechat-pi-bot-launchd.log`。运行日志默认在 `~/Library/Logs/wechat-pi-bot/`，也可在启动目录的 `config.toml` 中设置 `[log] directory`。

### Linux（systemd）

[服务模板](deploy/systemd/wechat-pi-bot.service)使用 `/root` 作为启动目录。安装前按实际环境检查 `WorkingDirectory`、`ExecStart`、`HOME`、`PATH`，并确认服务运行用户已配置好 Pi 和微信绑定。若改用普通用户，同时在 `[Service]` 下设置 `User=`。停止已有的前台实例后，在工程目录执行以下命令。

```sh
cargo build --locked --release
sudo install -m 0644 deploy/systemd/wechat-pi-bot.service /etc/systemd/system/wechat-pi-bot.service
sudo systemctl daemon-reload
sudo systemctl enable --now wechat-pi-bot
sudo systemctl status wechat-pi-bot
```

更新已运行的服务时，执行 `sudo systemctl restart wechat-pi-bot`。用 `sudo journalctl -u wechat-pi-bot -f` 查看启动错误。

## 配置

`run` 从启动目录读取可选的 [`config.toml`](config.toml)，修改后重启生效；省略的字段使用默认值。

| 字段 | 默认值 | 用途 |
| --- | --- | --- |
| `pi.idle_timeout_secs` | `7200` | Pi 连续空闲多少秒后回收，不限制任务执行时间（兼容旧键 `timeout_secs`） |
| `pi.working_directory` | `.` | Pi 的初始工作目录，相对路径基于启动目录；`/cd` 保存的目录优先 |
| `log.directory` | 系统日志目录 | 日志目录，相对路径基于启动目录 |
| `log.retain_days` | `7` | 轮转日志的保留天数 |
| `log.max_size_mib` | `20` | 单个日志文件的轮转阈值 |

项目附带的配置将日志写入 `logs/`。Pi 仍使用本机配置的模型。

## 微信对话命令

在已绑定的私聊里单独发送：

- `/h`、`/help`：显示命令
- `/ls [目录]`：列出文件，或按当前目录解析的相对目录
- `/cd <目录>`：切换到不同目录时回收 Pi，下次在新目录开启新对话
- `/clear`：删除本机对话记录
- `/new`：切换到新会话并回收当前 Pi
- `/restart`：重启
- `/esc` 中断当前任务，并退回尚未执行的输入
- `/later <内容>` 在当前任务结束后追加任务
- `/session` 查看 Pi 会话状态
- `/status` 查看运行状态、队列和待发数量
- `/drop [序号|前缀]` 列出队列，或按序号或匹配前缀删掉一条
- `/model [provider/model]` 列出或切换模型
- `/thinking [级别]` 查看或设置推理级别
- `/commands` 列出 Pi 技能、提示模板和扩展命令
- `/skill`：列出技能
- `/skill <名称> [参数]`：启用技能
- `/quit`、`/q`、`/exit`：结束当前对话并回收 Pi，微信 bot 继续运行

`/clear` 只删除本机 Pi 会话文件，**无法删除微信客户端里的历史消息**，iLink 接口没有提供这类能力。

选中的工作目录保存在 `.wechat-pi-bot/state.toml`，重启后继续使用。

## 文件

- `.wechat-pi-bot/state.toml`：微信登录凭证、轮询游标、待处理消息、待发回复、当前会话 ID 和工作目录。不要提交或分享。
- `.wechat-pi-bot/pi-agent-sessions/`：Pi 对话记录。
- `logs/`：运行日志，已排除在 Git 之外，不记录聊天正文或登录凭证。

## 注意事项

- Pi 以当前用户权限运行，并使用本机配置的工具。**这不是沙箱**，也不会逐次请求批准，只应绑定可信的微信账号。
- 消息及 Pi 读取的文件内容可能发送给配置的模型提供商。
- 对话复用一个 Pi RPC 进程。没有运行中或排队的任务时，连续空闲两小时才回收 Pi，不必等微信回复发送完成。下次发消息会按需启动 Pi 并续用原会话。空闲超时不会中止正在执行的任务。
- 任务执行中，普通消息像终端 Enter 一样调整当前任务。`/later` 等任务完成后再执行。`/esc` 中断任务，但不退出 Pi；被取消的待办会退回。长回复按 UTF-8 字符边界分段，每段最多 4000 字节。
- 游标与新消息一起落盘。待发回复按顺序独立发送。重启后继续处理尚未交给 Pi 的消息，补发使用同一个 `client_id`。已交给 Pi 的任务会报告中断，避免重复执行工具。实际去重由微信服务端决定。积压过多时会暂停收取或执行，等待队列清空。
- 需要交互的扩展弹窗会被取消并提示。终端专用交互需要在终端操作。

微信接口参考：[Tencent/openclaw-weixin](https://github.com/Tencent/openclaw-weixin) 2.4.10。
